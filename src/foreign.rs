//! Checks foreign keys.
//!
//! This is done at the end of each statement, when its changes are among those of
//! the transaction. So that two transactions don't break a foreign key together,
//! whoever refers to a key claims it, which several can do at once, and whoever
//! removes a key claims it alone. After that, both also look at what was committed
//! since the snapshot.
//!
//! Somebody who doesn't know a foreign key yet claims nothing. If it is committed
//! first, the other can't commit changes of the table that it refers to. Otherwise,
//! the transaction that adds the foreign key finds out with [`check_new`].

use std::collections::BTreeMap;

use crate::catalog::{self, Catalog, ForeignKey, Table};
use crate::changes::{self, Changes, Columns, KeyFinder, RowId, Scan, TableId};
use crate::error::{Error, Result};
use crate::lookup;
use crate::query::Source;
use crate::sql::ast::{CompareOp, Expr};
use crate::storage::btree;
use crate::storage::claims::Kind;
use crate::storage::entry;
use crate::storage::pager::Pager;
use crate::value::{Exact, Value};

/// What a statement does to the foreign keys of a table, and to those that refer
/// to it.
pub struct References<'c> {
    /// With the values that rows have got.
    added: Vec<Reference<'c>>,
    /// With the values that the table doesn't have any more, unless another of its
    /// rows has got them.
    removed: Vec<Reference<'c>>,
}

/// A foreign key, and some of its values.
struct Reference<'c> {
    key: &'c ForeignKey,
    /// The table that has the foreign key.
    from: &'c Table,
    /// The one that it refers to.
    to: &'c Table,
    /// By how they are encoded.
    values: BTreeMap<Vec<u8>, Vec<Value>>,
}

impl<'c> References<'c> {
    pub fn new(catalog: &'c Catalog, table: &'c Table) -> References<'c> {
        let reference = |from: &'c Table, key: &'c ForeignKey| Reference::new(catalog, from, key);
        References {
            added: table
                .foreign_keys
                .iter()
                .filter_map(|key| reference(table, key))
                .collect(),
            removed: catalog
                .references_to(table.id)
                .filter_map(|(from, key)| reference(from, key))
                .collect(),
        }
    }

    /// Adds a row that is inserted, changed or deleted, like
    /// [`changes::KeyChanges::add`].
    pub fn add(&mut self, old: Option<&[Value]>, new: Option<&[Value]>) -> Result<()> {
        for reference in &mut self.added {
            reference.add_new(&reference.key.columns, old, new)?;
        }
        for reference in &mut self.removed {
            reference.add_new(&reference.key.others, new, old)?;
        }
        Ok(())
    }

    /// Makes sure that each row refers to another that is there, once the changes of
    /// the statement are among those of the transaction.
    pub fn check(&self, source: &mut Source) -> Result<()> {
        for reference in &self.added {
            reference.check_added(source)?;
        }
        for reference in &self.removed {
            reference.check_removed(source)?;
        }
        Ok(())
    }
}

impl<'c> Reference<'c> {
    fn new(catalog: &'c Catalog, from: &'c Table, key: &'c ForeignKey) -> Option<Reference<'c>> {
        Some(Reference {
            key,
            from,
            to: catalog.table_with_id(key.table)?,
            values: BTreeMap::new(),
        })
    }

    /// Adds the values that `row` has in these columns, unless `other` has the same.
    fn add_new(
        &mut self,
        columns: &[usize],
        other: Option<&[Value]>,
        row: Option<&[Value]>,
    ) -> Result<()> {
        let values = |row: Option<&[Value]>| match row {
            Some(row) => values_in(row, columns),
            None => Ok(None),
        };
        if let Some(new) = values(row)? {
            let bytes = entry::encode(&new);
            if values(other)?.is_none_or(|old| entry::encode(&old) != bytes) {
                self.values.insert(bytes, new);
            }
        }
        Ok(())
    }

    /// Finds rows that the key refers to. The index is the same for the transaction
    /// as in the file, because it can't be dropped.
    fn finder(&self) -> Result<KeyFinder<'c>> {
        let index = self.to.unique_index(&self.key.others);
        Ok(KeyFinder::new(self.to, index.ok_or_else(no_index)?))
    }

    fn check_added(&self, source: &mut Source) -> Result<()> {
        if self.values.is_empty() {
            return Ok(());
        }
        let finder = self.finder()?;
        // Nobody else can remove what the transaction itself has added or changed.
        let mut others = Vec::new();
        for (bytes, values) in &self.values {
            let key = self.key_in(&finder.index().columns, values);
            if finder.is_own(source, &key) {
                continue;
            }
            if finder.find_stored(source, &key)?.is_none() {
                return Err(self.broken(source.catalog));
            }
            others.push((bytes, values));
        }
        let hashes = others.iter().map(|(bytes, _)| self.hash(bytes)).collect();
        if !self.claim(source.pager, Kind::Refer, hashes)? {
            return Ok(());
        }
        let newest = source.catalog.newest(source.pager)?;
        let to = match &newest {
            Some(newest) => newest.table_with_id(self.to.id),
            None => Some(self.to),
        };
        let index = to.and_then(|to| Some(&to.indexes[to.unique_index(&self.key.others)?]));
        source.pager.show_written();
        let result = others.iter().try_for_each(|(_, values)| {
            // Somebody may have dropped both tables.
            let index = index.ok_or_else(catalog::table_has_changed)?;
            let key = self.key_in(&index.columns, values);
            match btree::get(source.pager, index.root, &key)? {
                Some(_) => Ok(()),
                None => Err(is_gone()),
            }
        });
        changes::finish_check(source.pager, result)
    }

    fn check_removed(&self, source: &mut Source) -> Result<()> {
        let mut removed = self.values.clone();
        if !removed.is_empty() {
            // Another row can have got the key.
            let finder = self.finder()?;
            removed.retain(|_, values| {
                !finder.is_own(source, &self.key_in(&finder.index().columns, values))
            });
        }
        if removed.is_empty() {
            return Ok(());
        }
        let mut scan = self.scan(self.from, &removed);
        while let Some((_, row)) = scan.next(source.pager, source.changes)? {
            source.pager.interrupter().check()?;
            if self.refers_to(&row, &removed)? {
                return Err(Error::Constraint(format!(
                    "a row of table '{}' can't be changed or deleted, because the rule '{}' of \
                     table '{}' needs it: {}",
                    self.to.name,
                    self.key.name,
                    self.from.name,
                    self.key.sql(self.from, source.catalog)
                )));
            }
        }
        let hashes = removed.keys().map(|bytes| self.hash(bytes)).collect();
        let is_stored = matches!(self.from.id, TableId::Stored(_));
        if !self.claim(source.pager, Kind::Remove, hashes)? || !is_stored {
            return Ok(());
        }
        let newest = source.catalog.newest(source.pager)?;
        let from = match &newest {
            Some(newest) => newest.table_with_id(self.from.id),
            None => Some(self.from),
        };
        let Some(from) = from else {
            return Ok(());
        };
        source.pager.show_written();
        let result = self.look_for_new(source, from, &removed);
        changes::finish_check(source.pager, result)
    }

    /// Fails if a row in the file refers to one of the removed keys, unless the
    /// transaction has changed it.
    fn look_for_new(
        &self,
        source: &mut Source,
        from: &Table,
        removed: &BTreeMap<Vec<u8>, Vec<Value>>,
    ) -> Result<()> {
        let mut scan = self.scan(from, removed);
        let none = Changes::default();
        while let Some((id, row)) = scan.next(source.pager, &none)? {
            source.pager.interrupter().check()?;
            let is_changed = match id {
                RowId::Stored(id) => source.changes.has_changed(from.id, id),
                RowId::New(_) => false,
            };
            if !is_changed && self.refers_to(&row, removed)? {
                return Err(Error::Conflict(
                    "another transaction has added a row that refers to one that is changed or \
                     deleted"
                        .into(),
                ));
            }
        }
        Ok(())
    }

    /// Goes through the rows that may refer to these keys.
    fn scan(&self, from: &Table, keys: &BTreeMap<Vec<u8>, Vec<Value>>) -> Scan {
        let columns = from.columns_in([&self.key.columns[..]].into_iter());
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

    fn refers_to(&self, row: &[Value], keys: &BTreeMap<Vec<u8>, Vec<Value>>) -> Result<bool> {
        let values = values_in(row, &self.key.columns)?;
        Ok(values.is_some_and(|values| keys.contains_key(&entry::encode(&values))))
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
}

/// Checks the foreign keys that the transaction has added once more, for the rows
/// that it has changed. Others have `NULL` in a new column. This is for the newest
/// version of the file, which the commit is going to change, and has to happen
/// before it does that.
pub fn check_new(pager: &mut Pager, changes: &mut Changes, catalog: &Catalog) -> Result<()> {
    for (from, key) in catalog.new_foreign_keys() {
        let Some(reference) = Reference::new(catalog, from, key) else {
            continue;
        };
        let source = &mut Source {
            pager,
            changes,
            catalog,
            is_sample: false,
        };
        let finder = reference.finder()?;
        let columns = from.columns_in([&key.columns[..]].into_iter());
        let columns = Columns {
            first: columns.clone(),
            all: columns,
        };
        let mut scan = Scan::new(from, columns, None);
        scan.only_changed();
        while let Some((_, row)) = scan.next(source.pager, source.changes)? {
            source.pager.interrupter().check()?;
            let Some(values) = values_in(&row, &key.columns)? else {
                continue;
            };
            let bytes = reference.key_in(&finder.index().columns, &values);
            if !finder.is_own(source, &bytes) && finder.find_stored(source, &bytes)?.is_none() {
                return Err(is_gone());
            }
        }
    }
    Ok(())
}

/// The values of a row in these columns, if none is `NULL`.
fn values_in(row: &[Value], columns: &[usize]) -> Result<Option<Vec<Value>>> {
    let mut values = Vec::with_capacity(columns.len());
    for &column in columns {
        match row.get(column) {
            Some(Value::Null) => return Ok(None),
            Some(value) => values.push(value.clone()),
            None => return Err(Error::corrupt("a row has too few columns")),
        }
    }
    Ok(Some(values))
}

fn no_index() -> Error {
    Error::corrupt("what a foreign key refers to has no index")
}

fn is_gone() -> Error {
    Error::Conflict("another transaction has changed or deleted a row that is referred to".into())
}
