//! Checks foreign keys.
//!
//! This is done at the end of each statement, when its changes are among those of
//! the transaction, and so is what [`crate::actions`] adds to them. So that two
//! transactions don't break a foreign key together, whoever refers to a key claims
//! it, which several can do at once, and whoever removes a key claims it alone.
//! After that, both also look at what was committed since the snapshot.
//!
//! Somebody who doesn't know a foreign key yet claims nothing. If it is committed
//! first, the other can't commit changes of the table that it refers to. Otherwise,
//! the transaction that adds the foreign key finds out with
//! [`crate::rules::check_new`].

use std::collections::{BTreeMap, HashMap};

use crate::catalog::{self, Catalog, ForeignKey, Table};
use crate::changes::{self, Changes, Columns, KeyFinder, RowId, Scan, TableId};
use crate::error::{Error, Result};
use crate::lookup;
use crate::query::Source;
use crate::sql::ast::{Action, CompareOp, Expr};
use crate::storage::btree;
use crate::storage::claims::Kind;
use crate::storage::entry;
use crate::storage::pager::Pager;
use crate::value::{Exact, Value};

/// Values of the columns of a foreign key, by how they are encoded.
pub type Keys = BTreeMap<Vec<u8>, Vec<Value>>;

/// A foreign key with its tables.
#[derive(Clone, Copy)]
pub struct Reference<'c> {
    pub key: &'c ForeignKey,
    /// The table that has the foreign key.
    pub from: &'c Table,
    /// The one that it refers to.
    to: &'c Table,
}

/// What changes of rows do to the foreign keys of a table, and to those that refer
/// to it.
#[derive(Default)]
pub struct References<'c> {
    added: Vec<Added<'c>>,
    pub removed: Vec<Removed<'c>>,
}

/// For a foreign key of the table.
struct Added<'c> {
    reference: Reference<'c>,
    /// What rows refer to now, and didn't before.
    keys: Keys,
    /// The rows that refer to something else, with how the key was encoded that they
    /// referred to before. Only if this matters for `ON UPDATE`.
    rows: HashMap<RowId, Option<Vec<u8>>>,
    /// Whether the statement sets any of its columns. Then these are all rows, also if
    /// one has the same key as before.
    is_set: bool,
}

/// For a foreign key that refers to the table.
pub struct Removed<'c> {
    pub reference: Reference<'c>,
    /// The keys of deleted rows. Another row may have got them.
    pub deleted: Keys,
    /// The same for rows that have another key now.
    pub changed: Keys,
    /// The other keys, by how the old ones are encoded. They can have `NULL`s.
    pub new: Keys,
}

impl<'c> References<'c> {
    pub fn new(catalog: &'c Catalog, table: &'c Table) -> References<'c> {
        let reference = |from: &'c Table, key: &'c ForeignKey| Reference::new(catalog, from, key);
        let own = table.foreign_keys.iter();
        let own = own.filter_map(|key| reference(table, key));
        let others = catalog.references_to(table.id);
        let others = others.filter_map(|(from, key)| reference(from, key));
        References {
            added: own.map(Added::new).collect(),
            removed: others.map(Removed::new).collect(),
        }
    }

    /// To be called first, if the statement sets these columns itself.
    pub fn set_columns(&mut self, is_set: &[bool]) {
        for added in &mut self.added {
            let mut columns = added.reference.key.columns.iter();
            added.is_set = columns.any(|&column| is_set[column]);
        }
    }

    /// Adds an inserted row once it has an id.
    pub fn add_inserted(&mut self, id: RowId) {
        for added in &mut self.added {
            if added.reference.follows() {
                added.rows.insert(id, None);
            }
        }
    }

    /// Adds a row that is inserted, changed or deleted, like
    /// [`changes::KeyChanges::add`].
    pub fn add(
        &mut self,
        id: Option<RowId>,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
    ) -> Result<()> {
        for added in &mut self.added {
            let columns = &added.reference.key.columns;
            let (old, new) = (key_of(old, columns)?, key_of(new, columns)?);
            let old = old.map(|(old, _)| old);
            let is_same = old.as_ref() == new.as_ref().map(|(new, _)| new);
            if !is_same {
                added.keys.extend(new);
            }
            if let Some(id) = id
                && (!is_same || added.is_set)
                && added.reference.follows()
            {
                added.rows.insert(id, old);
            }
        }
        for removed in &mut self.removed {
            let columns = &removed.reference.key.others;
            let Some((bytes, values)) = key_of(old, columns)? else {
                continue;
            };
            let Some(new) = new else {
                removed.deleted.insert(bytes, values);
                continue;
            };
            if key_of(Some(new), columns)?.is_none_or(|(new, _)| new != bytes) {
                let new = columns.iter().map(|&column| new[column].clone());
                removed.new.insert(bytes.clone(), new.collect());
                removed.changed.insert(bytes, values);
            }
        }
        Ok(())
    }

    /// The rows that refer to something else now, each with the table and the name of
    /// the foreign key, and what was the key before.
    pub fn take_changed_rows(
        &mut self,
    ) -> impl Iterator<Item = (TableId, &'c str, RowId, Option<Vec<u8>>)> {
        self.added.iter_mut().flat_map(|added| {
            let Reference { key, from, .. } = added.reference;
            let rows = std::mem::take(&mut added.rows).into_iter();
            rows.map(move |(row, old)| (from.id, &key.name[..], row, old))
        })
    }

    /// Adds what other changes do, maybe of another table.
    pub fn merge(&mut self, others: References<'c>) {
        for other in others.added {
            let is_it = |added: &&mut Added| added.reference.is_same(other.reference);
            match self.added.iter_mut().find(is_it) {
                Some(added) => added.keys.extend(other.keys),
                None => self.added.push(other),
            }
        }
        for other in others.removed {
            let is_it = |removed: &&mut Removed| removed.reference.is_same(other.reference);
            match self.removed.iter_mut().find(is_it) {
                Some(removed) => {
                    removed.deleted.extend(other.deleted);
                    removed.changed.extend(other.changed);
                }
                None => self.removed.push(other),
            }
        }
    }

    /// Makes sure that each row refers to another that is there, once all changes of
    /// the statement are among those of the transaction.
    pub fn check(&self, source: &mut Source) -> Result<()> {
        for added in &self.added {
            added.check(source)?;
        }
        for removed in &self.removed {
            removed.check(source)?;
        }
        Ok(())
    }
}

impl<'c> Added<'c> {
    fn new(reference: Reference<'c>) -> Added<'c> {
        Added {
            reference,
            keys: Keys::new(),
            rows: HashMap::new(),
            is_set: false,
        }
    }

    fn check(&self, source: &mut Source) -> Result<()> {
        let reference = self.reference;
        if self.keys.is_empty() {
            return Ok(());
        }
        let finder = reference.finder()?;
        let (mut others, mut missing) = (Vec::new(), Keys::new());
        for (bytes, values) in &self.keys {
            let key = reference.key_in(&finder.index().columns, values);
            // Nobody else can remove what the transaction itself has added or changed.
            if finder.is_own(source, &key) {
                continue;
            }
            match finder.find_stored(source, &key)? {
                Some(_) => others.push((bytes, values)),
                None => _ = missing.insert(bytes.clone(), values.clone()),
            }
        }
        // The statement may have changed the row once more after this.
        if !missing.is_empty() && reference.is_used(source, &missing)? {
            return Err(reference.broken(source.catalog));
        }
        let hashes = others.iter().map(|(bytes, _)| reference.hash(bytes));
        if !reference.claim(source.pager, Kind::Refer, hashes.collect())? {
            return Ok(());
        }
        let newest = source.catalog.newest(source.pager)?;
        let to = match &newest {
            Some(newest) => newest.table_with_id(reference.to.id),
            None => Some(reference.to),
        };
        let index = to.and_then(|to| Some(&to.indexes[to.unique_index(&reference.key.others)?]));
        source.pager.show_written();
        let result = others.iter().try_for_each(|(_, values)| {
            // Somebody may have dropped both tables.
            let index = index.ok_or_else(catalog::table_has_changed)?;
            let key = reference.key_in(&index.columns, values);
            match btree::get(source.pager, index.root, &key)? {
                Some(_) => Ok(()),
                None => Err(Error::Conflict(
                    "another transaction has changed or deleted a row that is referred to".into(),
                )),
            }
        });
        changes::finish_check(source.pager, result)
    }
}

impl<'c> Removed<'c> {
    fn new(reference: Reference<'c>) -> Removed<'c> {
        Removed {
            reference,
            deleted: Keys::new(),
            changed: Keys::new(),
            new: Keys::new(),
        }
    }

    /// Fails if rows refer to these keys and the action for them is `RESTRICT`.
    pub fn check_restricted(&self, source: &mut Source) -> Result<()> {
        let Reference { key, .. } = self.reference;
        for (action, keys) in [
            (key.on_delete, &self.deleted),
            (key.on_update, &self.changed),
        ] {
            if action == Action::Restrict && self.reference.is_used(source, keys)? {
                return Err(self.reference.needed(source.catalog));
            }
        }
        Ok(())
    }

    fn check(&self, source: &mut Source) -> Result<()> {
        if self.deleted.is_empty() && self.changed.is_empty() {
            return Ok(());
        }
        let reference = self.reference;
        // Another row can have got the key.
        let finder = reference.finder()?;
        let is_gone = |values: &Vec<Value>| {
            !finder.is_own(source, &reference.key_in(&finder.index().columns, values))
        };
        let gone = |keys: &Keys| -> Keys {
            let keys = keys.iter().filter(|(_, values)| is_gone(values));
            keys.map(|(bytes, values)| (bytes.clone(), values.clone()))
                .collect()
        };
        let (mut removed, changed) = (gone(&self.deleted), gone(&self.changed));
        let Reference { key, .. } = reference;
        for (action, keys) in [(key.on_delete, &removed), (key.on_update, &changed)] {
            // Others have been done to all rows that referred to them. But the default
            // may be what has gone.
            if matches!(action, Action::None | Action::SetDefault)
                && reference.is_used(source, keys)?
            {
                return Err(reference.needed(source.catalog));
            }
        }
        removed.extend(changed);
        let hashes = removed.keys().map(|bytes| reference.hash(bytes)).collect();
        let is_stored = matches!(reference.from.id, TableId::Stored(_));
        if !reference.claim(source.pager, Kind::Remove, hashes)? || !is_stored {
            return Ok(());
        }
        let newest = source.catalog.newest(source.pager)?;
        let from = match &newest {
            Some(newest) => newest.table_with_id(reference.from.id),
            None => Some(reference.from),
        };
        let Some(from) = from else {
            return Ok(());
        };
        source.pager.show_written();
        let result = reference.look_for_new(source, from, &removed);
        changes::finish_check(source.pager, result)
    }
}

impl<'c> Reference<'c> {
    pub fn new(
        catalog: &'c Catalog,
        from: &'c Table,
        key: &'c ForeignKey,
    ) -> Option<Reference<'c>> {
        let to = catalog.table_with_id(key.table)?;
        Some(Reference { key, from, to })
    }

    /// Whether its rows change when the keys that they refer to do.
    fn follows(&self) -> bool {
        !matches!(self.key.on_update, Action::None | Action::Restrict)
    }

    fn is_same(&self, other: Reference) -> bool {
        self.from.id == other.from.id && self.key.name == other.key.name
    }

    /// Finds rows that the key refers to. The index is the same for the transaction
    /// as in the file, because it can't be dropped.
    pub fn finder(&self) -> Result<KeyFinder<'c>> {
        let index = self.to.unique_index(&self.key.others);
        let index =
            index.ok_or_else(|| Error::corrupt("what a foreign key refers to has no index"))?;
        Ok(KeyFinder::new(self.to, index))
    }

    /// Fails if what a row refers to isn't there.
    pub fn test(&self, source: &mut Source, finder: &KeyFinder, row: &[Value]) -> Result<()> {
        let Some((_, values)) = key_of(Some(row), &self.key.columns)? else {
            return Ok(());
        };
        let key = self.key_in(&finder.index().columns, &values);
        match finder.is_there(source, &key)? {
            true => Ok(()),
            false => Err(self.broken(source.catalog)),
        }
    }

    /// Whether any row refers to one of these keys.
    fn is_used(&self, source: &mut Source, keys: &Keys) -> Result<bool> {
        if keys.is_empty() {
            return Ok(false);
        }
        let columns = self.from.columns_in([&self.key.columns[..]].into_iter());
        let mut scan = self.scan(self.from, columns, keys);
        while let Some((_, row)) = scan.next(source.pager, source.changes)? {
            source.pager.interrupter().check()?;
            if self.key_in_row(&row, keys)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Fails if a row in the file refers to one of the removed keys, unless the
    /// transaction has changed it.
    fn look_for_new(&self, source: &mut Source, from: &Table, removed: &Keys) -> Result<()> {
        let columns = from.columns_in([&self.key.columns[..]].into_iter());
        let mut scan = self.scan(from, columns, removed);
        let none = Changes::default();
        while let Some((id, row)) = scan.next(source.pager, &none)? {
            source.pager.interrupter().check()?;
            let is_changed = match id {
                RowId::Stored(id) => source.changes.has_changed(from.id, id),
                RowId::New(_) => false,
            };
            if !is_changed && self.key_in_row(&row, removed)?.is_some() {
                return Err(Error::Conflict(
                    "another transaction has added a row that refers to one that is changed or \
                     deleted"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    /// Goes through the rows that may refer to these keys. `columns` are those that
    /// are needed.
    pub fn scan(&self, from: &Table, columns: Vec<bool>, keys: &Keys) -> Scan {
        let columns = Columns {
            first: columns.clone(),
            all: columns,
        };
        let mut values = keys.values();
        let condition = match self.key.columns[..] {
            [column] => Expr::In {
                operand: Box::new(Expr::Column(column)),
                list: values.map(|v| Expr::Literal(Exact(v[0].clone()))).collect(),
                negated: false,
            },
            _ => {
                let condition = |values: &Vec<Value>| {
                    let parts = self.key.columns.iter().zip(values);
                    let parts = parts.map(|(&column, value)| {
                        let (column, value) =
                            (Expr::Column(column), Expr::Literal(Exact(value.clone())));
                        Expr::Compare(CompareOp::Eq, Box::new(column), Box::new(value))
                    });
                    Expr::And(parts.collect())
                };
                match (values.next(), keys.len()) {
                    (Some(values), 1) => condition(values),
                    _ => Expr::Or(keys.values().map(condition).collect()),
                }
            }
        };
        Scan::new(from, columns, lookup::find(from, &condition))
    }

    /// The key that a row refers to, if it is one of these. Returns how it is encoded.
    pub fn key_in_row(&self, row: &[Value], keys: &Keys) -> Result<Option<Vec<u8>>> {
        let key = key_of(Some(row), &self.key.columns)?;
        Ok(key
            .map(|(bytes, _)| bytes)
            .filter(|bytes| keys.contains_key(bytes)))
    }

    /// Claims keys of the other table. Returns whether anything was committed since
    /// the snapshot, so that the caller has to look at it.
    fn claim(&self, pager: &mut Pager, kind: Kind, mut hashes: Vec<u64>) -> Result<bool> {
        // Nobody else can see a table that the transaction has created.
        let TableId::Stored(number) = self.to.id else {
            return Ok(false);
        };
        if hashes.is_empty() {
            return Ok(false);
        }
        hashes.sort_unstable();
        hashes.dedup();
        pager.claim_as(number, kind, &hashes)?;
        // Two keys can have the same hash, so this doesn't rely on which are new.
        pager.look_for_changes()
    }

    /// What a key is claimed under. Another foreign key may refer to other columns.
    fn hash(&self, key: &[u8]) -> u64 {
        let others = self.key.others.iter();
        let mut bytes: Vec<u8> = others
            .flat_map(|&place| (place as u16).to_le_bytes())
            .collect();
        bytes.extend(key);
        changes::hash(&bytes)
    }

    /// The key of these values in a unique index with these columns.
    fn key_in(&self, columns: &[usize], values: &[Value]) -> Vec<u8> {
        let mut key = Vec::new();
        for column in columns {
            // It has the same columns, so each is there.
            if let Some(place) = self.key.others.iter().position(|other| other == column) {
                key.extend(entry::encode(&values[place..=place]));
            }
        }
        key
    }

    fn broken(&self, catalog: &Catalog) -> Error {
        Error::Constraint(format!(
            "a row of table '{}' breaks the rule '{}': {}",
            self.from.name,
            self.key.name,
            self.key.sql(self.from, catalog)
        ))
    }

    fn needed(&self, catalog: &Catalog) -> Error {
        Error::Constraint(format!(
            "a row of table '{}' can't be changed or deleted, because the rule '{}' of table '{}' \
             needs it: {}",
            self.to.name,
            self.key.name,
            self.from.name,
            self.key.sql(self.from, catalog)
        ))
    }
}

/// The values of a row in these columns, and how they are encoded, unless there is no
/// row or one of them is `NULL`.
fn key_of(row: Option<&[Value]>, columns: &[usize]) -> Result<Option<(Vec<u8>, Vec<Value>)>> {
    let Some(row) = row else {
        return Ok(None);
    };
    let mut values = Vec::with_capacity(columns.len());
    for &column in columns {
        match row.get(column) {
            Some(Value::Null) => return Ok(None),
            Some(value) => values.push(value.clone()),
            None => return Err(Error::corrupt("a row has too few columns")),
        }
    }
    Ok(Some((entry::encode(&values), values)))
}
