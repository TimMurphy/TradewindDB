//! The changes of a transaction, which are held in memory until it commits.
//!
//! They are kept as rows rather than pages, and replayed on the tables at
//! commit. That way, they don't depend on which page a row is in.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{Bound, ControlFlow};

use crate::catalog::{self, Build, Catalog, Index, Table};
use crate::error::{Error, Result};
use crate::foreign::References;
use crate::identity::Numbers;
use crate::lookup::{Lookup, Ordered};
use crate::query::Source;
use crate::storage::btree::{self, Cursor, Key, Near};
use crate::storage::large::{NewRow, Pending, Values, Writer};
use crate::storage::pager::{PageNo, Pager};
use crate::storage::{entry, row};
use crate::value::Value;

/// Identifies a table during a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TableId {
    /// A table in the file, by its number.
    Stored(u32),
    /// A table that the transaction created, counting from 0. It gets its
    /// number at commit.
    New(usize),
}

/// Identifies a row of a table during a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// The large values of the rows above that aren't in the file yet, and how
    /// many there ever were.
    large: Pending,
    next_large: u64,
    /// For the column that gets its numbers automatically.
    numbers: Numbers,
    /// For each index of the table, the unique keys of all the rows above.
    keys: Vec<HashSet<Vec<u8>>>,
}

/// What a statement does to the unique keys of a table.
pub struct KeyChanges<'c> {
    /// For each of the table's indexes.
    indexes: Vec<IndexKeys>,
    pub references: References<'c>,
}

#[derive(Default)]
struct IndexKeys {
    /// Those that rows had before, and don't have any more.
    removed: Vec<Vec<u8>>,
    /// Those of changed rows that stay the same.
    kept: Vec<Vec<u8>>,
    added: Vec<Vec<u8>>,
}

impl KeyChanges<'_> {
    pub fn new<'c>(catalog: &'c Catalog, table: &'c Table) -> KeyChanges<'c> {
        KeyChanges {
            indexes: Vec::new(),
            references: References::new(catalog, table),
        }
    }

    /// Adds a row that is inserted, changed or deleted. `old` is what it was
    /// before, and `new` is what it will be. Fails if that has too large a key.
    /// An inserted row has no id yet.
    pub fn add(
        &mut self,
        table: &Table,
        id: Option<RowId>,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
    ) -> Result<()> {
        self.indexes
            .resize_with(table.indexes.len(), IndexKeys::default);
        for (index, keys) in table.indexes.iter().zip(&mut self.indexes) {
            if !index.is_usable() {
                continue;
            }
            if let (Some(old), Some(new)) = (old, new)
                && index.has_same_values(old, new)
            {
                // The entry stays as it is, and only a unique index has a key.
                if index.unique {
                    keys.kept.extend(index.unique_key(new)?);
                }
                continue;
            }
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
        self.references.add(id, old, new)
    }
}

/// The rows that a transaction has changed.
#[derive(Default)]
pub struct Changes {
    tables: BTreeMap<TableId, TableChanges>,
}

impl Changes {
    /// Adds a row, and returns its id.
    pub fn insert(&mut self, table: TableId, row: NewRow) -> RowId {
        let changes = self.tables.entry(table).or_default();
        let row = row.add_to(&mut changes.large, &mut changes.next_large);
        let number = changes.next;
        changes.new.insert(number, row);
        changes.next += 1;
        RowId::New(number)
    }

    /// Changes the content of a row that a [`Scan`] found.
    pub fn replace(&mut self, table: TableId, id: RowId, row: NewRow) -> Result<()> {
        let changes = self.tables.entry(table).or_default();
        let row = row.add_to(&mut changes.large, &mut changes.next_large);
        let kept = match changes.large.is_empty() {
            true => Vec::new(),
            false => row::references(&row)?,
        };
        let old = match id {
            RowId::Stored(key) => changes.stored.insert(key, Some(row)).flatten(),
            RowId::New(number) => changes.new.insert(number, row),
        };
        changes.forget_large(old, &kept)
    }

    /// Deletes a row that a [`Scan`] found.
    pub fn remove(&mut self, table: TableId, id: RowId) -> Result<()> {
        let changes = self.tables.entry(table).or_default();
        let old = match id {
            RowId::Stored(key) => changes.stored.insert(key, None).flatten(),
            RowId::New(number) => changes.new.remove(&number),
        };
        changes.forget_large(old, &[])
    }

    /// Whether the transaction has changed or deleted a row in the file.
    pub fn has_changed(&self, table: TableId, row: u64) -> bool {
        let changes = self.tables.get(&table);
        changes.is_some_and(|changes| changes.stored.contains_key(&row))
    }

    /// The large values of a table that aren't in the file yet.
    fn large(&self, table: TableId) -> Option<&Pending> {
        self.tables.get(&table).map(|changes| &changes.large)
    }

    pub fn is_empty(&self) -> bool {
        self.tables.is_empty()
    }

    /// The numbers that the transaction has for a table. They have to be put back.
    pub fn take_numbers(&mut self, table: &Table) -> Numbers {
        let changes = self.tables.get_mut(&table.id);
        changes.map_or_else(Numbers::default, |c| std::mem::take(&mut c.numbers))
    }

    pub fn put_numbers(&mut self, table: &Table, numbers: Numbers) {
        // A statement that did nothing mustn't look like a change.
        if numbers != Numbers::default() {
            self.tables.entry(table.id).or_default().numbers = numbers;
        }
    }

    /// The tables that have changes.
    pub fn tables(&self) -> impl Iterator<Item = TableId> {
        self.tables.keys().copied()
    }

    /// Whether a table has any rows, also counting those that the transaction has
    /// deleted from the file.
    pub fn has_rows(&self, pager: &mut Pager, table: &Table) -> Result<bool> {
        let changes = self.tables.get(&table.id);
        Ok(changes.is_some_and(|changes| !changes.new.is_empty())
            || matches!(table.id, TableId::Stored(_))
                && btree::last_key::<u64>(pager, table.root)?.is_some())
    }

    /// Forgets the changes of a table that the transaction has dropped.
    pub fn forget(&mut self, table: TableId) {
        self.tables.remove(&table);
    }

    /// Forgets everything.
    pub fn clear(&mut self) {
        self.tables.clear();
    }

    /// Makes the changes in the pages of the tables and their indexes.
    /// `catalog` must have given the tables that the transaction created their
    /// root pages. `newest` is for the others, if somebody else has changed
    /// definitions since the snapshot. If this fails, the caller rolls the pager
    /// back.
    pub fn apply(
        &self,
        pager: &mut Pager,
        catalog: &Catalog,
        newest: Option<&Catalog>,
    ) -> Result<()> {
        for (&id, changes) in &self.tables {
            let catalog = match id {
                TableId::Stored(_) => newest.unwrap_or(catalog),
                TableId::New(_) => catalog,
            };
            let table = catalog.table_with_id(id);
            changes.apply(pager, table.ok_or_else(catalog::table_has_changed)?)?;
        }
        Ok(())
    }
}

impl TableChanges {
    /// Forgets the large values of a row that is gone, except those that the new
    /// one has too.
    fn forget_large(&mut self, old: Option<Vec<u8>>, kept: &[row::Reference]) -> Result<()> {
        if let Some(old) = old
            && !self.large.is_empty()
        {
            for reference in row::references(&old)? {
                if !kept.contains(&reference) {
                    self.large.remove(&reference.number);
                }
            }
        }
        Ok(())
    }

    fn apply(&self, pager: &mut Pager, table: &Table) -> Result<()> {
        let root = table.root;
        // The transaction that drops an index has freed its pages by now.
        let indexes = table.indexes.iter().filter(|index| !index.is_dropped());
        let mut indexes: Vec<_> = indexes
            .map(|index| Target {
                index,
                failed: false,
            })
            .collect();
        let columns = indexes.iter().map(|target| &target.index.columns[..]);
        let columns = table.columns_in(columns);
        let values = Values {
            root: table.values,
            pending: Some(&self.large),
        };
        let mut writer = Writer::new(table.values, &self.large);
        // Rows can take over each other's keys, so all old entries go before
        // there are any new ones. Both are sorted first, for each index, so that those
        // of many rows are done one page after the other. The rows are in that order
        // already.
        let mut old_entries = vec![Vec::new(); indexes.len()];
        let mut entries = vec![Vec::new(); indexes.len()];
        let mut removed = Vec::new();
        let mut near = Near::default();
        for (&id, row) in &self.stored {
            if !indexes.is_empty() || table.values != 0 {
                let cell = btree::get_near(pager, root, &id, &mut near)?;
                let cell = cell.ok_or_else(|| Error::corrupt("a row is missing"))?;
                let cell = cell.to_vec();
                let old_row = values.row(pager, Cow::Borrowed(&cell))?;
                let mut old = values.decode(pager, &old_row, &columns)?;
                table.complete(&mut old, &columns)?;
                writer.remove(pager, &cell, &old_row, row.as_deref())?;
                let new = match row {
                    Some(row) => {
                        let mut new = values.decode(pager, row, &columns)?;
                        table.complete(&mut new, &columns)?;
                        Some(new)
                    }
                    None => None,
                };
                for (number, target) in indexes.iter_mut().enumerate() {
                    if target.failed || !target.index.has_row(id) {
                        continue;
                    }
                    if new
                        .as_ref()
                        .is_some_and(|new| target.index.has_same_values(&old, new))
                    {
                        continue;
                    }
                    let old = target.index.entry(&old, id)?;
                    let new = match &new {
                        Some(new) => target.entry(new, id)?,
                        None => None,
                    };
                    if new.as_ref() != Some(&old) {
                        old_entries[number].push(old.0);
                        entries[number].extend(new);
                    }
                }
            }
            match row {
                Some(row) => {
                    let cell = writer.add(pager, row)?;
                    btree::replace_near(pager, root, &id, &cell, &mut near)?;
                }
                None => removed.push(id),
            }
        }
        btree::remove_all(pager, root, &removed)?;
        for (target, mut keys) in indexes.iter().zip(old_entries) {
            keys.sort_unstable();
            btree::remove_all(pager, target.index.root, &keys)?;
        }
        for (target, mut entries) in indexes.iter_mut().zip(entries) {
            entries.sort_unstable();
            let mut near = Near::default();
            for entry in &entries {
                target.add(pager, entry, &mut near)?;
            }
        }
        let first = match self.new.is_empty() {
            true => 0,
            false => next_id(pager, root)?,
        };
        for (id, row) in (first..).zip(self.new.values()) {
            let cell = writer.add(pager, row)?;
            btree::insert(pager, root, &id, &cell)?;
        }
        if writer.root != table.values {
            catalog::set_values(pager, table, writer.root)?;
        }
        writer.finish(pager)?;
        if table.identity().is_some() && self.numbers.last > 0 {
            catalog::raise_last_number(pager, table, self.numbers.last)?;
        }
        if !indexes.is_empty() {
            for (id, row) in (first..).zip(self.new.values()) {
                let mut row = values.decode(pager, row, &columns)?;
                table.complete(&mut row, &columns)?;
                for target in &mut indexes {
                    if target.index.has_row(id)
                        && let Some(entry) = target.entry(&row, id)?
                    {
                        target.add(pager, &entry, &mut Near::default())?;
                    }
                }
            }
        }
        for target in indexes.iter().filter(|target| target.failed) {
            catalog::set_build(pager, table, target.index, Build::Failed)?;
        }
        Ok(())
    }
}

/// An index to which a commit adds entries.
///
/// The transaction has made sure that they fit, but only for the indexes that it
/// knew. If an entry doesn't fit one that is new, the transaction has to be run
/// again, and then knows the index. One that is still being built mustn't get in
/// the way like that. It fails instead, and gets no more entries.
struct Target<'t> {
    index: &'t Index,
    failed: bool,
}

impl Target<'_> {
    /// The entry of a row, or `None` if the index can't have it and has failed.
    fn entry(&mut self, row: &[Value], id: u64) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        match self.index.entry(row, id) {
            Ok(entry) => Ok(Some(entry)),
            Err(Error::Limit(_)) => self.does_not_fit().map(|()| None),
            Err(e) => Err(e),
        }
    }

    fn add(
        &mut self,
        pager: &mut Pager,
        (key, value): &(Vec<u8>, Vec<u8>),
        near: &mut Near,
    ) -> Result<()> {
        let root = self.index.root;
        if !self.failed && !btree::insert_new_near(pager, root, key, value, near)? {
            self.does_not_fit()?;
        }
        Ok(())
    }

    fn does_not_fit(&mut self) -> Result<()> {
        if self.index.build == Build::Finished {
            return Err(same_key());
        }
        self.failed = true;
        Ok(())
    }
}

fn same_key() -> Error {
    Error::Conflict(
        "another transaction has changed a row with the same key, or created an index that a row \
         doesn't fit"
            .into(),
    )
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
    catalog: &Catalog,
    table: &Table,
    keys: &KeyChanges,
) -> Result<()> {
    for (number, (index, keys)) in table.indexes.iter().zip(&keys.indexes).enumerate() {
        if keys.removed.is_empty() && keys.kept.is_empty() && keys.added.is_empty() {
            continue;
        }
        // Nobody else can see tables that the transaction created.
        let is_stored = matches!(table.id, TableId::Stored(_));
        if is_stored && index.number != 0 {
            claim_keys(pager, catalog, index, keys)?;
        }
        // So is an index that came with a new column.
        let is_stored = is_stored && index.number != 0;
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
                return Err(table.duplicate(index));
            }
            if !is_stored {
                continue;
            }
            if let Some(value) = btree::get(pager, index.root, key)? {
                // The index still has what changed rows had before.
                let row = entry::row_id(key, value)?;
                if !changes.stored.contains_key(&row) {
                    return Err(table.duplicate(index));
                }
            }
        }
    }
    Ok(())
}

/// Finds the rows that have keys of one of a table's unique indexes, as the
/// transaction sees them. It mustn't change any rows while this is used.
pub struct KeyFinder<'t> {
    table: &'t Table,
    /// The place of the index among those of the table.
    number: usize,
    /// The rows that the transaction has changed, by their keys. They are only read
    /// once one of them is needed.
    own: Option<HashMap<Vec<u8>, RowId>>,
}

impl KeyFinder<'_> {
    pub fn new(table: &Table, number: usize) -> KeyFinder<'_> {
        KeyFinder {
            table,
            number,
            own: None,
        }
    }

    pub fn index(&self) -> &Index {
        &self.table.indexes[self.number]
    }

    /// Whether others know the index.
    fn is_stored(&self) -> bool {
        matches!(self.table.id, TableId::Stored(_)) && self.index().number != 0
    }

    /// Whether the transaction itself has added or changed the row with this key.
    pub fn is_own(&self, source: &Source, key: &Vec<u8>) -> bool {
        let changes = source.changes.tables.get(&self.table.id);
        let own = changes.and_then(|changes| changes.keys.get(self.number));
        own.is_some_and(|own| own.contains(key))
    }

    /// Whether there is a row with this key.
    pub fn is_there(&self, source: &mut Source, key: &Vec<u8>) -> Result<bool> {
        Ok(self.is_own(source, key) || self.find_stored(source, key)?.is_some())
    }

    pub fn find(&mut self, source: &mut Source, key: &Vec<u8>) -> Result<Option<RowId>> {
        if self.is_own(source, key) {
            let own = match &self.own {
                Some(own) => own,
                None => self.own.insert(self.read_own(source)?),
            };
            return own.get(key).copied().map(Some).ok_or_else(disagrees);
        }
        self.find_stored(source, key)
    }

    /// The same for those that the transaction hasn't changed.
    pub fn find_stored(&self, source: &mut Source, key: &Vec<u8>) -> Result<Option<RowId>> {
        if !self.is_stored() {
            return Ok(None);
        }
        let Some(value) = btree::get(source.pager, self.index().root, key)? else {
            return Ok(None);
        };
        let row = entry::row_id(key, value)?;
        // If the transaction has changed the row, that has another key now.
        let is_changed = source.changes.has_changed(self.table.id, row);
        Ok((!is_changed).then_some(RowId::Stored(row)))
    }

    fn read_own(&self, source: &mut Source) -> Result<HashMap<Vec<u8>, RowId>> {
        let columns = self
            .table
            .columns_in([&self.index().columns[..]].into_iter());
        let columns = Columns {
            first: columns.clone(),
            all: columns,
        };
        let mut scan = Scan::new(self.table, columns, None);
        scan.only_changed();
        let mut own = HashMap::new();
        while let Some((id, row)) = scan.next(source.pager, source.changes)? {
            if let Some(key) = self.index().unique_key(&row)? {
                own.insert(key, id);
            }
        }
        Ok(own)
    }
}

/// Claims keys of a unique index before the transaction changes who has them.
fn claim_keys(pager: &mut Pager, catalog: &Catalog, index: &Index, keys: &IndexKeys) -> Result<()> {
    let claimed = keys.removed.iter().chain(&keys.added);
    let mut hashes: Vec<_> = claimed.map(|key| hash(key)).collect();
    if hashes.is_empty() {
        return Ok(());
    }
    hashes.sort_unstable();
    hashes.dedup();
    pager.claim(index.number, &hashes)?;
    // Two keys can have the same hash. A key may therefore be claimed already,
    // but not compared yet, so this doesn't rely on which of them are new. The
    // removed ones belong to rows that have been compared.
    if keys.added.is_empty() || !pager.look_for_changes()? {
        return Ok(());
    }
    // If somebody has dropped the index, its pages are used for other things.
    // If it has been built again, it has others.
    let Some(root) = catalog.newest_root(pager, index)? else {
        return Ok(());
    };
    let result = check_unchanged(pager, (index.root, root), &keys.added, same_key);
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
pub fn claim(pager: &mut Pager, catalog: &Catalog, table: &Table, ids: &[RowId]) -> Result<()> {
    // Nobody else can see the rows and tables that the transaction created.
    let TableId::Stored(number) = table.id else {
        return Ok(());
    };
    let stored = ids.iter().filter_map(|id| match id {
        RowId::Stored(key) => Some(*key),
        RowId::New(_) => None,
    });
    let new = pager.claim(number, &stored.collect::<Vec<_>>())?;
    if new.is_empty() || !pager.look_for_changes()? {
        return Ok(());
    }
    // Its pages are used for other things then.
    if !catalog.still_has_table(pager, table)? {
        return finish_check(pager, Err(catalog::table_has_changed()));
    }
    // From now on nobody else can change them, so one look is enough.
    let conflict = || Error::Conflict("another transaction has changed the same row".into());
    let result = check_unchanged(pager, (table.root, table.root), &new, conflict);
    finish_check(pager, result)
}

/// Fails with `conflict` if one of the keys has another value now than in the
/// snapshot, or is only in one of them. `roots` are those of the tree in the snapshot
/// and now. [`finish_check`] has to follow.
fn check_unchanged<K: Key>(
    pager: &mut Pager,
    roots: (PageNo, PageNo),
    keys: &[K],
    conflict: impl Fn() -> Error,
) -> Result<()> {
    for key in keys {
        pager.show_snapshot();
        let before = btree::get(pager, roots.0, key)?.map(<[u8]>::to_vec);
        pager.show_written();
        if btree::get(pager, roots.1, key)? != before.as_deref() {
            return Err(conflict());
        }
    }
    Ok(())
}

/// Goes back to reading the snapshot. After a conflict, makes sure that the
/// next one has what the transaction conflicts with.
pub fn finish_check(pager: &mut Pager, result: Result<()>) -> Result<()> {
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
    let first = next_id(pager, root)?;
    for (id, row) in (first..).zip(rows) {
        btree::insert(pager, root, &id, row)?;
    }
    Ok(first)
}

/// The key for the next row.
fn next_id(pager: &mut Pager, root: PageNo) -> Result<u64> {
    let last = btree::last_key(pager, root)?.unwrap_or(0);
    // Nobody can insert as many rows as there are between these two.
    match last < u64::MAX / 2 {
        true => Ok(last + 1),
        false => Err(Error::Limit("the table has run out of row ids".into())),
    }
}

/// Which columns of a table a scan gets.
#[derive(Clone)]
pub struct Columns {
    /// Those that decide whether a row is of interest. A scan reads these of
    /// every row. Includes those of the indexes that it uses.
    pub first: Vec<bool>,
    /// Those that are needed after that too. The large ones among them are only
    /// there after [`Scan::read_rest`].
    pub all: Vec<bool>,
}

impl Columns {
    pub fn add(&mut self, index: &Index) {
        for &column in &index.columns {
            self.first[column] = true;
            self.all[column] = true;
        }
    }
}

/// Gets the values out of encoded rows.
#[derive(Clone)]
struct Reader {
    columns: Columns,
    /// What columns have that were added after the row, for each place. Empty if
    /// there are none.
    added: Vec<Option<Value>>,
    /// The root of the tree for large values.
    root: PageNo,
    /// The large values of the last row that haven't been read.
    rest: Vec<(usize, row::Reference)>,
    /// The last row as it is encoded, if that is needed.
    encoded: Option<Vec<u8>>,
}

impl Reader {
    fn new(table: &Table, columns: Columns) -> Reader {
        let has_added = table.columns.iter().any(|column| column.added.is_some());
        let added = table.columns.iter().filter(|_| has_added);
        Reader {
            columns,
            added: added.map(|column| column.added.clone()).collect(),
            root: table.values,
            rest: Vec::new(),
            encoded: None,
        }
    }

    /// Puts the values of a row that has just been found into `row`, in place of what that
    /// had. If the row isn't in the tree, returns where it is instead. It then has to be
    /// read from there, once its page isn't needed any more, which [`Reader::finish`] does.
    fn take(&mut self, cell: &[u8], row: &mut Vec<Value>) -> Result<Option<row::Reference>> {
        if let Some(reference) = row::moved_row(cell)? {
            return Ok(Some(reference));
        }
        if let Some(encoded) = &mut self.encoded {
            encoded.clear();
            encoded.extend(cell);
        }
        self.rest.clear();
        row::decode_some_into(cell, &self.columns.all, row, &mut self.rest)?;
        while let Some(Some(value)) = self.added.get(row.len()) {
            row.push(match self.columns.all[row.len()] {
                true => value.clone(),
                false => Value::Null,
            });
        }
        Ok(None)
    }

    /// Completes the row, with the values that are needed first. `moved` is what
    /// [`Reader::take`] returned.
    fn finish(
        &mut self,
        pager: &mut Pager,
        moved: Option<row::Reference>,
        large: Option<&Pending>,
        row: &mut Vec<Value>,
    ) -> Result<()> {
        if moved.is_none() && self.rest.is_empty() {
            return Ok(());
        }
        let values = self.values(large);
        if let Some(reference) = moved
            && self.take(&values.read(pager, reference)?, row)?.is_some()
        {
            return Err(Error::corrupt("a row is damaged"));
        }
        if !self.rest.is_empty() {
            let rest = std::mem::take(&mut self.rest).into_iter();
            let first = &self.columns.first;
            let is_first = |place: usize| first.get(place) == Some(&true);
            let (first, rest): (Vec<_>, _) = rest.partition(|(place, _)| is_first(*place));
            self.rest = rest;
            values.fill(pager, row, first)?;
        }
        Ok(())
    }

    fn read_rest(
        &mut self,
        pager: &mut Pager,
        row: &mut [Value],
        large: Option<&Pending>,
    ) -> Result<()> {
        if self.rest.is_empty() {
            return Ok(());
        }
        let rest = std::mem::take(&mut self.rest);
        self.values(large).fill(pager, row, rest)
    }

    fn values<'c>(&self, pending: Option<&'c Pending>) -> Values<'c> {
        Values {
            root: self.root,
            pending,
        }
    }
}

/// Gets the values out of the rows of a table that a [`Scan`] would read, for those who go
/// through many of its pages at the same time, and have no pager for what isn't in them.
#[derive(Clone)]
pub struct Decoder(Reader);

impl Decoder {
    /// Puts the values of a row, as a leaf has it, into `row`, in place of what that had.
    /// Returns `false` if some of what is wanted of the row is elsewhere.
    pub fn decode(&mut self, cell: &[u8], row: &mut Vec<Value>) -> Result<bool> {
        Ok(self.0.take(cell, row)?.is_none() && self.0.rest.is_empty())
    }

    /// The columns that every row has its values for.
    pub fn first_columns(&self) -> &[bool] {
        &self.0.columns.first
    }
}

/// Goes through the rows of a table as a transaction sees them: those in the
/// file with its changes made, and those that it inserted. With lookups, rows
/// in the file that none of them leads to are left out, but not those that the
/// transaction has changed.
///
/// This borrows nothing, so the transaction mustn't change between rows.
pub struct Scan {
    table: TableId,
    /// The root page of the table, if it is in the file.
    root: PageNo,
    reader: Reader,
    part: Part,
    /// How many rows this has looked at, also deleted ones.
    count: u64,
}

/// What a scan goes through at the moment. Each part is followed by the next.
enum Part {
    /// No row is of interest.
    Nothing,
    /// The rows that the lookups lead to, which have to be found first.
    Lookup(Vec<Lookup>),
    Found(FoundRows),
    /// The whole tree of the table, which has to be found first.
    Table,
    Tree(Cursor<u64>),
    /// The changed rows after the one with this id, for which the index doesn't
    /// know what they have now.
    Changed(Bound<u64>),
    /// The inserted rows after the one with this number.
    New(Bound<u64>),
    /// Only these rows, which have to be there.
    Rows(std::vec::IntoIter<RowId>),
}

impl Scan {
    pub fn new(table: &Table, mut columns: Columns, lookups: Option<Vec<Lookup>>) -> Scan {
        // These show whether the index agrees with the table.
        for lookup in lookups.iter().flatten() {
            columns.add(&lookup.index);
        }
        let part = match (table.id, lookups) {
            (TableId::New(_), _) => Part::New(Bound::Unbounded),
            (_, Some(lookups)) if lookups.is_empty() => Part::Nothing,
            (TableId::Stored(_), Some(lookups)) => Part::Lookup(lookups),
            (TableId::Stored(_), None) => Part::Table,
        };
        Scan {
            table: table.id,
            root: table.root,
            reader: Reader::new(table, columns),
            part,
            count: 0,
        }
    }

    /// Only reads these rows, in this order.
    pub fn of_rows(table: &Table, columns: Columns, ids: Vec<RowId>) -> Scan {
        Scan {
            part: Part::Rows(ids.into_iter()),
            ..Scan::new(table, columns, None)
        }
    }

    /// The root page of the table and what reads its rows, if this is about to go through
    /// all rows of a table in the file, none of which the transaction has changed.
    pub fn whole_table(&self, changes: &Changes) -> Option<(PageNo, Decoder)> {
        let is_whole = matches!(self.part, Part::Table)
            && matches!(self.table, TableId::Stored(_))
            && !changes.tables.contains_key(&self.table)
            && self.reader.encoded.is_none();
        is_whole.then(|| (self.root, Decoder(self.reader.clone())))
    }

    /// Leaves out all rows that haven't been read yet.
    pub fn skip_all(&mut self) {
        self.part = Part::Nothing;
    }

    /// To be called before the first row.
    pub fn set_columns(&mut self, mut columns: Columns) {
        for lookup in self.lookups().into_iter().flatten() {
            columns.add(&lookup.index);
        }
        self.reader.columns = columns;
    }

    /// From now on, [`Scan::encoded`] has the last row.
    pub fn keep_encoded(&mut self) {
        self.reader.encoded = Some(Vec::new());
    }

    /// The values of the last row, as they are encoded.
    pub fn encoded(&self) -> Result<Vec<&[u8]>> {
        row::split(self.reader.encoded.as_deref().unwrap_or_default())
    }

    /// Adds what is missing to the last row that this has returned.
    pub fn read_rest(
        &mut self,
        pager: &mut Pager,
        changes: &Changes,
        row: &mut [Value],
    ) -> Result<()> {
        self.reader.read_rest(pager, row, changes.large(self.table))
    }

    /// The columns that are there before that.
    pub fn first_columns(&self) -> &[bool] {
        &self.reader.columns.first
    }

    /// The lookups that this goes by, before its first row.
    pub fn lookups(&self) -> Option<&[Lookup]> {
        match &self.part {
            Part::Lookup(lookups) => Some(lookups),
            Part::Nothing => Some(&[]),
            _ => None,
        }
    }

    /// How many rows this has looked at so far.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Starts again, only with the rows that the transaction has changed or
    /// inserted.
    pub fn only_changed(&mut self) {
        self.part = match self.table {
            TableId::New(_) => Part::New(Bound::Unbounded),
            TableId::Stored(_) => Part::Changed(Bound::Unbounded),
        };
    }

    pub fn next(
        &mut self,
        pager: &mut Pager,
        changes: &Changes,
    ) -> Result<Option<(RowId, Vec<Value>)>> {
        let mut row = Vec::new();
        let id = self.next_into(pager, changes, &mut row)?;
        Ok(id.map(|id| (id, row)))
    }

    /// Puts the next row into `row`, in place of what that had, and returns its id. This
    /// uses the memory of `row` again, which takes less time than [`Scan::next`].
    pub fn next_into(
        &mut self,
        pager: &mut Pager,
        changes: &Changes,
        row: &mut Vec<Value>,
    ) -> Result<Option<RowId>> {
        let reader = &mut self.reader;
        let changes = changes.tables.get(&self.table);
        let large = changes.map(|changes| &changes.large);
        let changed = |id: u64| changes.and_then(|changes| changes.stored.get(&id));
        let root = self.root;
        loop {
            self.count += 1;
            match &mut self.part {
                Part::Nothing => return Ok(None),
                Part::Lookup(_) => {
                    let Part::Lookup(lookups) = std::mem::replace(&mut self.part, Part::Table)
                    else {
                        unreachable!()
                    };
                    self.part = Part::Found(FoundRows::new(root, lookups));
                }
                Part::Found(rows) => match rows.next(pager, reader, row)? {
                    Some(id) if changed(id).is_none() => return Ok(Some(RowId::Stored(id))),
                    Some(_) => {}
                    None => self.part = Part::Changed(Bound::Unbounded),
                },
                Part::Rows(ids) => {
                    let Some(id) = ids.next() else {
                        return Ok(None);
                    };
                    let cell = match id {
                        RowId::Stored(id) => match changed(id) {
                            Some(row) => row.as_deref(),
                            None => btree::get(pager, root, &id)?,
                        },
                        RowId::New(number) => {
                            let row = changes.and_then(|changes| changes.new.get(&number));
                            row.map(|row| &row[..])
                        }
                    };
                    let moved = reader.take(cell.ok_or_else(disagrees)?, row)?;
                    reader.finish(pager, moved, large, row)?;
                    return Ok(Some(id));
                }
                Part::Table => self.part = Part::Tree(Cursor::new(pager, root)?),
                Part::Tree(cursor) => match cursor.next(pager)? {
                    Some((id, cell)) => {
                        let cell = match changes {
                            None => cell,
                            Some(_) => match changed(id) {
                                None => cell,
                                Some(Some(row)) => row,
                                Some(None) => continue,
                            },
                        };
                        let moved = reader.take(cell, row)?;
                        reader.finish(pager, moved, large, row)?;
                        return Ok(Some(RowId::Stored(id)));
                    }
                    None => self.part = Part::New(Bound::Unbounded),
                },
                Part::Changed(last) => {
                    // There can be many deleted rows in a row.
                    pager.interrupter().check()?;
                    let rows =
                        changes.map(|changes| changes.stored.range((*last, Bound::Unbounded)));
                    match rows.and_then(|mut rows| rows.next()) {
                        Some((&id, cell)) => {
                            *last = Bound::Excluded(id);
                            if let Some(cell) = cell {
                                let moved = reader.take(cell, row)?;
                                reader.finish(pager, moved, large, row)?;
                                return Ok(Some(RowId::Stored(id)));
                            }
                        }
                        None => self.part = Part::New(Bound::Unbounded),
                    }
                }
                Part::New(last) => {
                    let rows = changes.map(|changes| changes.new.range((*last, Bound::Unbounded)));
                    let Some((&number, cell)) = rows.and_then(|mut rows| rows.next()) else {
                        return Ok(None);
                    };
                    *last = Bound::Excluded(number);
                    let moved = reader.take(cell, row)?;
                    reader.finish(pager, moved, large, row)?;
                    return Ok(Some(RowId::New(number)));
                }
            }
        }
    }
}

/// About how many rows a table has for the transaction.
pub fn estimate_rows(source: &mut Source, table: &Table) -> Result<u64> {
    let new = source.changes.tables.get(&table.id);
    let new = new.map_or(0, |changes| changes.new.len() as u64);
    Ok(match table.id {
        TableId::Stored(_) => new + btree::estimate_entries::<u64>(source.pager, table.root)?,
        TableId::New(_) => new,
    })
}

/// If the next row that a lookup needs is at most this many ids further, the
/// ones before it are read as well, which takes less time than going down the
/// tree again.
const NEAR: u64 = 30;

/// Gets rows of a table in the file by their ids.
struct Rows {
    /// The table's root page.
    root: PageNo,
    /// Where the last row was, and its id.
    last: Option<(Cursor<u64>, u64)>,
}

impl Rows {
    fn new(root: PageNo) -> Rows {
        Rows { root, last: None }
    }

    /// Puts the row with this id, which is from an index, into `row`.
    fn get(
        &mut self,
        pager: &mut Pager,
        id: u64,
        reader: &mut Reader,
        row: &mut Vec<Value>,
    ) -> Result<()> {
        let mut cursor = match self.last.take() {
            Some((cursor, last)) if id > last && id - last <= NEAR => cursor,
            _ => Cursor::at(pager, self.root, &id)?,
        };
        let moved = loop {
            match cursor.next(pager)? {
                Some((key, _)) if key < id => {}
                Some((key, cell)) if key == id => break reader.take(cell, row)?,
                _ => return Err(disagrees()),
            }
        };
        self.last = Some((cursor, id));
        // What others have added to the transaction isn't in the file.
        reader.finish(pager, moved, None, row)
    }
}

fn disagrees() -> Error {
    Error::corrupt("an index doesn't agree with its table")
}

/// The rows in the file that parts of indexes lead to.
///
/// Going through the table in the order of the index would mean reading pages
/// again and again if there are many rows. So as many ids as there is space for
/// are sorted first.
struct FoundRows {
    rows: Rows,
    lookups: Vec<Lookup>,
    /// The place of the lookup that is being used.
    current: usize,
    /// The place of its range that comes next.
    range: usize,
    /// Where that range goes on, if it has been begun.
    cursor: Option<Cursor<Vec<u8>>>,
    /// Ids that this lookup leads to.
    ids: std::vec::IntoIter<u64>,
}

impl FoundRows {
    fn new(root: PageNo, lookups: Vec<Lookup>) -> FoundRows {
        FoundRows {
            rows: Rows::new(root),
            lookups,
            current: 0,
            range: 0,
            cursor: None,
            ids: Vec::new().into_iter(),
        }
    }

    /// Puts the next row into `row`, and returns its id.
    fn next(
        &mut self,
        pager: &mut Pager,
        reader: &mut Reader,
        row: &mut Vec<Value>,
    ) -> Result<Option<u64>> {
        loop {
            let Some(id) = self.ids.next() else {
                if self.find_ids(pager)? {
                    continue;
                }
                if self.current + 1 == self.lookups.len() {
                    return Ok(None);
                }
                (self.current, self.range) = (self.current + 1, 0);
                continue;
            };
            self.rows.get(pager, id, reader, row)?;
            let is_in = |lookup: &Lookup| -> Result<bool> {
                Ok(lookup.contains(&lookup.index.entry(row, id)?.0))
            };
            // If the row belongs somewhere else, others may be missing here.
            if !is_in(&self.lookups[self.current])? {
                return Err(disagrees());
            }
            let mut is_new = true;
            for lookup in &self.lookups[..self.current] {
                is_new = is_new && !is_in(lookup)?;
            }
            if is_new {
                return Ok(Some(id));
            }
        }
    }

    /// Finds the next ids that the current lookup leads to, as many as there is
    /// space for. Returns whether there were any.
    fn find_ids(&mut self, pager: &mut Pager) -> Result<bool> {
        let lookup = &self.lookups[self.current];
        let root = lookup.index.root;
        let most = (pager.memory() / size_of::<u64>()).max(1);
        let mut ids = Vec::new();
        while ids.len() < most
            && let Some(range) = lookup.ranges.get(self.range)
        {
            if range.single {
                if let Some(value) = btree::get(pager, root, &range.start)? {
                    ids.push(entry::row_id(&range.start, value)?);
                }
                self.range += 1;
                continue;
            }
            let cursor = match &mut self.cursor {
                Some(cursor) => cursor,
                None => self.cursor.insert(Cursor::at(pager, root, &range.start)?),
            };
            match cursor.next(pager)? {
                Some((key, value)) if range.contains(key) => ids.push(entry::row_id(key, value)?),
                _ => {
                    self.cursor = None;
                    self.range += 1;
                }
            }
        }
        ids.sort_unstable();
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(disagrees());
        }
        self.ids = ids.into_iter();
        Ok(self.ids.len() > 0)
    }
}

/// What [`read_in_order`] does with the rows.
pub trait Found {
    /// Whether a row is of interest. It only has the columns that are needed
    /// first.
    fn is_wanted(&mut self, pager: &mut Pager, row: &[Value]) -> Result<bool>;
    /// Is given such a row with all columns, and decides whether to go on.
    fn add(&mut self, pager: &mut Pager, row: Vec<Value>) -> Result<ControlFlow<()>>;
}

/// Reads rows in the order of an index, without those that the transaction has
/// changed. Returns `false` if it stopped because it has looked at `most`
/// entries, rather than because `found` said so or there are no more.
pub fn read_in_order(
    pager: &mut Pager,
    changes: &Changes,
    table: &Table,
    mut columns: Columns,
    part: &Ordered,
    mut most: u64,
    found: &mut dyn Found,
) -> Result<bool> {
    let TableId::Stored(_) = table.id else {
        return Ok(true);
    };
    let changed = changes.tables.get(&table.id);
    let (index, range) = (&part.index, &part.range);
    columns.add(index);
    let mut reader = Reader::new(table, columns);
    let mut rows = Rows::new(table.root);
    let mut cursor = match part.descending {
        false => Cursor::at(pager, index.root, &range.start)?,
        true => Cursor::before(pager, index.root, range.end.as_ref())?,
    };
    loop {
        let entry = match part.descending {
            false => cursor.next(pager)?,
            true => cursor.previous(pager)?,
        };
        let Some((key, value)) = entry.filter(|(key, _)| range.contains(key)) else {
            return Ok(true);
        };
        if most == 0 {
            return Ok(false);
        }
        most -= 1;
        let id = entry::row_id(key, value)?;
        if changed.is_some_and(|changes| changes.stored.contains_key(&id)) {
            continue;
        }
        let key = key.to_vec();
        let mut row = Vec::new();
        rows.get(pager, id, &mut reader, &mut row)?;
        if index.entry(&row, id)?.0 != key {
            return Err(disagrees());
        }
        if found.is_wanted(pager, &row)? {
            reader.read_rest(pager, &mut row, None)?;
            if found.add(pager, row)?.is_break() {
                return Ok(true);
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::collections::BTreeMap;

    use std::collections::BTreeSet;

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

    /// Makes sure that nothing is damaged. Returns how many entries the indexes of all
    /// tables have.
    pub fn check_indexes(db: &mut Database) -> usize {
        try_check_indexes(db).unwrap()
    }

    /// Only fails if the disk does.
    pub fn try_check_indexes(db: &mut Database) -> Result<usize> {
        let problems = db.check()?;
        if problems.iter().any(|p| p.message.contains("I/O error")) {
            return Err(Error::Io(std::io::Error::other("the disk fails")));
        }
        assert!(problems.is_empty(), "{problems:#?}");
        db.pager.begin()?;
        let catalog = Catalog::load(&mut db.pager)?;
        let mut count = 0;
        for index in catalog.tables().flat_map(|table| &table.indexes) {
            let mut cursor = Cursor::<Vec<u8>>::new(&mut db.pager, index.root)?;
            while cursor.next(&mut db.pager)?.is_some() {
                count += 1;
            }
        }
        db.pager.end();
        Ok(count)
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
        for seed in 0..40 {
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
                    terms.push(match random.below(12) {
                        0 => format!("{value} {op} {name}"),
                        1 => format!("({name} {op} {value} OR a = 1)"),
                        2 => format!("{name} IS NULL"),
                        3 | 4 => {
                            let list = [column; 3].map(|column| literal(&mut random, column));
                            format!("{name} IN ({value}, {})", list.join(", "))
                        }
                        5 => {
                            let id = literal(&mut random, 0);
                            format!("({name} {op} {value} OR id = {id} OR c IS NULL AND a > 1)")
                        }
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
                    4 | 5 => {
                        // The id at the end leaves only one order.
                        let orders = ["id", "a, b, id", "b, id", "c, a, id", "a, c, id"];
                        let mut order = orders[random.below(5) as usize].to_string();
                        if random.below(2) == 0 {
                            order = order.replace(',', " DESC,") + " DESC";
                        }
                        let limit = [1, 3, 20][random.below(3) as usize];
                        let offset = random.below(3);
                        format!(
                            "SELECT * FROM TABLE WHERE {condition} ORDER BY {order} LIMIT {limit} OFFSET {offset}"
                        )
                    }
                    6 => {
                        let ends = ["MIN(id)", "MAX(id)", "MIN(b)", "MAX(a)", "MIN(c)", "MIN(a)"];
                        let mut end = || ends[random.below(6) as usize];
                        format!("SELECT {}, {} FROM TABLE WHERE {condition}", end(), end())
                    }
                    _ => format!("SELECT * FROM TABLE WHERE {condition}"),
                };
                let is_sorted = sql.contains("ORDER") || !sql.starts_with("SELECT *");
                let is_end = sql == "COMMIT" || sql == "ROLLBACK";
                if !sql.contains("TABLE") {
                    if db.in_transaction() == is_end {
                        db.execute(&sql).unwrap();
                    }
                    continue;
                }
                db.pager
                    .set_memory([1, 100, 1 << 20][random.below(3) as usize]);
                let [expected, result] = ["plain", "keyed"].map(|table| {
                    let result = db.execute(&sql.replace("TABLE", table)).unwrap();
                    match result {
                        QueryResult::Rows { columns, mut rows } => {
                            let id = |row: &Vec<Value>| match row[0] {
                                Value::Integer(id) => id,
                                _ => unreachable!(),
                            };
                            if !is_sorted {
                                rows.sort_by_key(id);
                            }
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

    /// A condition that fails for one of the rows shows whether that was read.
    #[test]
    fn the_first_rows_are_read_from_an_index() {
        let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
        db.execute(
            "CREATE TABLE t (a INTEGER, b INTEGER NOT NULL, c INTEGER, UNIQUE (b), UNIQUE (c, a))",
        )
        .unwrap();
        // In the middle of every order.
        let values: Vec<_> = (0..5000)
            .map(|i| format!("({i}, {}, {})", (i * 7 + 2500 * 6) % 5000, i / 2500))
            .collect();
        let sql = format!("INSERT INTO t VALUES {}", values.join(", "));
        db.execute(&sql).unwrap();
        db.execute("INSERT INTO t VALUES (NULL, 9999, 0)").unwrap();
        let sound = "1 / (a - 1250) <> 7 AND 1 / (a - 3750) <> 7";
        for (sql, expected) in [
            ("SELECT b FROM t WHERE TEST ORDER BY b LIMIT 2", Some(0)),
            (
                "SELECT b FROM t WHERE TEST ORDER BY b DESC, a LIMIT 2",
                Some(4999),
            ),
            ("SELECT MIN(b) FROM t WHERE TEST", Some(0)),
            ("SELECT MAX(b) + 1, MIN(b) FROM t WHERE TEST", Some(5000)),
            (
                "SELECT a FROM t WHERE c = 1 AND TEST ORDER BY a LIMIT 1",
                Some(2500),
            ),
            ("SELECT MIN(a) FROM t WHERE c = 0 AND TEST", Some(0)),
            (
                "SELECT MAX(a) FROM t WHERE TEST AND c = 1 AND a < 4000",
                Some(3999),
            ),
            ("SELECT b FROM t WHERE TEST LIMIT 1", Some(0)),
            // Nothing helps with these, or it would take too long.
            ("SELECT MIN(a) FROM t WHERE TEST", None),
            ("SELECT a FROM t WHERE TEST ORDER BY a LIMIT 1", None),
            ("SELECT b FROM t WHERE TEST ORDER BY b", None),
            ("SELECT b FROM t WHERE TEST ORDER BY b, -a LIMIT 2000", None),
            (
                "SELECT b FROM t WHERE TEST AND b > 4500 - b ORDER BY b LIMIT 2",
                None,
            ),
            (
                "SELECT DISTINCT b FROM t WHERE TEST ORDER BY b LIMIT 2",
                None,
            ),
            ("SELECT COUNT(b), MIN(b) FROM t WHERE TEST", None),
            ("SELECT MIN(b) FROM t WHERE TEST GROUP BY a", None),
        ] {
            match (db.execute(&sql.replace("TEST", sound)), expected) {
                (Ok(QueryResult::Rows { rows, .. }), Some(first)) => {
                    assert_eq!(rows[0][0], Value::Integer(first), "{sql}");
                }
                (Err(Error::Arithmetic(_)), None) => {}
                (other, _) => panic!("{sql}: {other:?}"),
            }
        }
        // Giving up makes no difference to the result.
        for memory in [1, 1 << 20] {
            db.pager.set_memory(memory);
            for sql in [
                "SELECT b FROM t WHERE b > 9000 - b ORDER BY b LIMIT 2",
                "SELECT b FROM t WHERE b > 4500 ORDER BY b LIMIT 2",
            ] {
                let result = db.execute(sql).unwrap();
                let QueryResult::Rows { rows, .. } = result else {
                    unreachable!()
                };
                assert_eq!(rows, [[4501], [4502]].map(|row| row.map(Value::Integer)));
            }
        }
    }

    /// Creates and drops indexes between random changes, on a table whose rows
    /// often have the same values. The model is a list of rows, and the columns
    /// of the unique indexes.
    #[test]
    fn indexes_come_and_go() {
        let (mut created, mut dropped, mut refused) = (0, 0, 0);
        for seed in 0..60 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
            db.build_rows = 1 + random.below(12) as usize;
            db.execute("CREATE TABLE t (a INTEGER, b INTEGER)").unwrap();
            type Model = (Vec<[i64; 2]>, BTreeMap<String, Option<Vec<usize>>>);
            let mut model: Model = Default::default();
            let mut committed = model.clone();
            let is_allowed = |(rows, indexes): &Model| {
                indexes.values().flatten().all(|columns| {
                    let keys = rows.iter().map(|row| columns.iter().map(|&c| row[c]));
                    let keys: BTreeSet<Vec<_>> = keys.map(Iterator::collect).collect();
                    keys.len() == rows.len()
                })
            };
            for _ in 0..80 {
                let name = ["i", "j", "k"][random.below(3) as usize];
                let (x, y) = (random.below(60) as i64, random.below(60) as i64);
                let in_transaction = db.in_transaction();
                let mut expected = model.clone();
                let mut is_error = false;
                let sql = match random.below(12) {
                    0 if !in_transaction => "BEGIN".into(),
                    0 | 1 if in_transaction => {
                        let commit = random.below(3) > 0;
                        if !commit {
                            expected = committed.clone();
                        }
                        if commit { "COMMIT" } else { "ROLLBACK" }.into()
                    }
                    2..=4 if !in_transaction => {
                        is_error = model.1.contains_key(name);
                        let unique = random.below(2) == 0;
                        let (columns, list) =
                            [(vec![0], "a"), (vec![1], "b"), (vec![1, 0], "b, a")]
                                [random.below(3) as usize]
                                .clone();
                        expected.1.insert(name.into(), unique.then_some(columns));
                        let unique = if unique { "UNIQUE " } else { "" };
                        format!("CREATE {unique}INDEX {name} ON t ({list})")
                    }
                    5 => {
                        is_error = expected.1.remove(name).is_none();
                        format!("DROP INDEX {name}")
                    }
                    6 => {
                        expected.0.retain(|row| row[0] < x || row[0] > x + 9);
                        format!("DELETE FROM t WHERE a >= {x} AND a <= {}", x + 9)
                    }
                    7 => {
                        let rows = expected.0.iter_mut().filter(|row| row[1] == y);
                        rows.for_each(|row| row[0] = x);
                        format!("UPDATE t SET a = {x} WHERE b = {y}")
                    }
                    _ => {
                        expected.0.extend([[x, y], [y, x]]);
                        format!("INSERT INTO t VALUES ({x}, {y}), ({y}, {x})")
                    }
                };
                is_error |= !is_allowed(&expected);
                let result = db.execute(&sql);
                assert_eq!(result.is_err(), is_error, "seed {seed}: {sql}: {result:?}");
                if !is_error {
                    model = expected;
                    created += u32::from(sql.starts_with("CREATE"));
                    dropped += u32::from(sql.starts_with("DROP"));
                } else if in_transaction {
                    db.execute("ROLLBACK").unwrap();
                    model = committed.clone();
                }
                refused += u32::from(matches!(result, Err(Error::Constraint(_))));
                for condition in ["", " WHERE a >= 20 AND a < 40", " WHERE b = 7"] {
                    let result = db.execute(&format!("SELECT * FROM t{condition}")).unwrap();
                    let QueryResult::Rows { mut rows, .. } = result else {
                        unreachable!()
                    };
                    let fits = |row: &&[i64; 2]| match condition {
                        "" => true,
                        " WHERE b = 7" => row[1] == 7,
                        _ => row[0] >= 20 && row[0] < 40,
                    };
                    let expected = model.0.iter().filter(fits);
                    let mut expected: Vec<_> = expected
                        .map(|row| row.map(Value::Integer).to_vec())
                        .collect();
                    let order = |row: &Vec<Value>| format!("{row:?}");
                    rows.sort_by_key(order);
                    expected.sort_by_key(order);
                    assert_eq!(rows, expected, "seed {seed}: {sql}{condition}");
                }
                if !db.in_transaction() {
                    committed = model.clone();
                    let mut other = Database::open_on(Box::new(disk.clone())).unwrap();
                    let count = check_indexes(&mut other);
                    assert_eq!(count, model.0.len() * model.1.len(), "seed {seed}: {sql}");
                }
            }
        }
        assert!(
            created > 300 && dropped > 150 && refused > 200,
            "{created}, {dropped}, {refused}"
        );
    }

    #[test]
    fn an_index_that_does_not_agree_with_its_table_is_noticed() {
        let lookups = [
            "a = 2",
            "a > 1",
            "b = 2 AND a = 2",
            "b IN (2, 5) OR a = 7",
            "a > 1 ORDER BY a LIMIT 9",
            "TRUE ORDER BY b DESC LIMIT 2",
        ];
        // Takes away the row, or gives it other values.
        for row in [None, Some([9, 2]), Some([2, 9])] {
            let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
            db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b INTEGER, UNIQUE (b, a))")
                .unwrap();
            db.execute("INSERT INTO t VALUES (1, 1), (2, 2), (3, 3)")
                .unwrap();
            let root = db.catalog.table("t").unwrap().root;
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
                Some([2, _]) => [false, false, true, true, false, true],
                // This row is still where the range leads to.
                Some(_) => [true, false, true, false, true, true],
                None => [true; 6],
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
