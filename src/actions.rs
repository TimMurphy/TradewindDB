//! Does what foreign keys ask for when the rows that they refer to are changed or
//! deleted.
//!
//! A statement changes its own rows first. Then, foreign key by foreign key, the rows
//! that refer to them are deleted or changed too, and after that those that refer to
//! these. All foreign keys are checked at the end.

use std::collections::{HashMap, VecDeque};

use crate::catalog::{Catalog, Table};
use crate::changes::{self, Changes, KeyChanges, RowId, TableId};
use crate::error::Result;
use crate::exec::{self, NewValues, Updater};
use crate::foreign::{Keys, Reference, References, Removed};
use crate::query::Source;
use crate::sql::ast::{Action, Expr};
use crate::storage::entry;
use crate::storage::pager::Pager;
use crate::time::Timestamp;
use crate::value::{Exact, Value};

/// Ends a statement that has added its changes of rows of a table to `changes`.
/// Checks the keys, and does the same for the changes that these cause. If this
/// fails, all have to be forgotten, with all others of the transaction.
pub fn finish<'c>(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &'c Catalog,
    table: &Table,
    mut keys: KeyChanges<'c>,
    now: Timestamp,
) -> Result<()> {
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    let mut all = References::default();
    let mut run = Run {
        pager,
        changes,
        catalog,
        now,
        changed: HashMap::new(),
        followed: Vec::new(),
    };
    run.add_changed(&mut keys.references, true);
    let mut queue = VecDeque::from([keys.references]);
    while let Some(mut references) = queue.pop_front() {
        for removed in &references.removed {
            removed.check_restricted(&mut run.source())?;
        }
        for removed in &mut references.removed {
            let reference = removed.reference;
            let caused = match reference.key.on_delete {
                Action::None | Action::Restrict => None,
                Action::Cascade => run.delete(reference, &removed.deleted)?,
                action => run.update(removed, true, action)?,
            };
            queue.extend(caused);
            let caused = match reference.key.on_update {
                Action::None | Action::Restrict => None,
                action => {
                    let Reference { key, from, .. } = reference;
                    let new = std::mem::take(&mut removed.new);
                    run.followed.push((from.id, &key.name, new));
                    run.update(removed, false, action)?
                }
            };
            queue.extend(caused);
        }
        all.merge(references);
    }
    all.check(&mut run.source())
}

struct Run<'r, 'c> {
    pager: &'r mut Pager,
    changes: &'r mut Changes,
    catalog: &'c Catalog,
    now: Timestamp,
    /// The rows that refer to something else now, by the table and the name of the
    /// foreign key. Only for those that follow changed keys.
    changed: HashMap<(TableId, &'c str, RowId), Changed>,
    /// For these foreign keys, how the keys that they refer to have changed, in order.
    /// Has the new ones, by how the old ones are encoded.
    followed: Vec<(TableId, &'c str, Keys)>,
}

struct Changed {
    /// Whether the statement says so itself.
    is_set: bool,
    /// What it referred to before the statement, if anything.
    old: Option<Vec<u8>>,
    /// How often it was changed.
    count: usize,
}

/// How often what a row refers to can change during a statement. It takes more than
/// one step if several parts of a key follow others. Foreign keys that refer to each
/// other could go on for ever.
const MAX_STEPS: usize = 100;

impl<'c> Run<'_, 'c> {
    fn source(&mut self) -> Source<'_> {
        Source {
            pager: self.pager,
            changes: self.changes,
            catalog: self.catalog,
            is_sample: false,
        }
    }

    /// Deletes the rows that refer to these keys.
    fn delete(&mut self, reference: Reference<'c>, keys: &Keys) -> Result<Option<References<'c>>> {
        if keys.is_empty() {
            return Ok(None);
        }
        let from = reference.from;
        let mut scan = reference.scan(from, exec::used_columns(from, &None), keys);
        let (mut ids, mut removed) = (Vec::new(), KeyChanges::new(self.catalog, from));
        while let Some((id, row)) = scan.next(self.pager, self.changes)? {
            self.pager.interrupter().check()?;
            if reference.key_in_row(&row, keys)?.is_some() {
                removed.add(from, Some(id), Some(&row), None)?;
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return Ok(None);
        }
        exec::remove_rows(self.pager, self.changes, self.catalog, from, &ids)?;
        self.end(from, removed)
    }

    /// Lets the rows that refer to these keys refer to something else, or nothing.
    fn update(
        &mut self,
        removed: &Removed<'c>,
        is_deleted: bool,
        action: Action,
    ) -> Result<Option<References<'c>>> {
        let keys = match is_deleted {
            true => &removed.deleted,
            false => &removed.changed,
        };
        if keys.is_empty() {
            return Ok(None);
        }
        let Reference { from, key, .. } = removed.reference;
        let width = from.columns.len();
        let mut values = NewValues::new();
        for (place, &column) in key.columns.iter().enumerate() {
            let definition = &from.columns[column];
            let value = match action {
                // The new key comes after the row.
                Action::Cascade => Expr::Column(width + place),
                Action::SetDefault if definition.identity.is_some() => Expr::Default,
                Action::SetDefault => {
                    Expr::Literal(Exact(exec::default_value(definition, self.now)?))
                }
                _ => Expr::Literal(Exact(Value::Null)),
            };
            values.push((column, value));
        }
        let used = from.columns_in([&key.columns[..]].into_iter());
        let updater = Updater::new(from, values, self.now, used, &None)?;
        let mut numbers = self.changes.take_numbers(from);
        let mut scan = removed.reference.scan(from, updater.used.clone(), keys);
        scan.keep_encoded();
        let (mut rows, mut all) = (Vec::new(), KeyChanges::new(self.catalog, from));
        while let Some((id, mut row)) = scan.next(self.pager, self.changes)? {
            self.pager.interrupter().check()?;
            let Some(old) = removed.reference.key_in_row(&row, keys)? else {
                continue;
            };
            let mut first = &old;
            // What the statement has changed already may look like an old key.
            if let Some(changed) = self.changed.get(&(from.id, &key.name, id))
                && !is_deleted
            {
                let Some(before) = &changed.old else {
                    continue;
                };
                if changed.is_set || changed.count > MAX_STEPS {
                    continue;
                }
                first = before;
            }
            if action == Action::Cascade {
                match self.follow(removed.reference, first) {
                    Some(new) if entry::encode(new) != old => row.extend_from_slice(new),
                    _ => continue,
                }
            }
            let new = updater.change(&mut self.source(), &mut numbers, &row)?;
            all.add(from, Some(id), Some(&row[..width]), Some(&new))?;
            rows.push((id, updater.encode(&new, &scan.encoded()?)?));
        }
        if rows.is_empty() {
            self.changes.put_numbers(from, numbers);
            return Ok(None);
        }
        exec::replace_rows(self.pager, self.changes, self.catalog, from, rows, numbers)?;
        self.end(from, all)
    }

    /// What the key that a row referred to before the statement is now, if it has
    /// changed.
    fn follow(&self, Reference { key, from, .. }: Reference, old: &[u8]) -> Option<&[Value]> {
        let mut found: Option<&Vec<Value>> = None;
        for (table, name, new) in &self.followed {
            if *table == from.id && *name == key.name {
                let next = match found {
                    Some(values) => new.get(&entry::encode(values)),
                    None => new.get(old),
                };
                found = next.or(found);
            }
        }
        found.map(|values| &values[..])
    }

    fn end(&mut self, table: &Table, mut keys: KeyChanges<'c>) -> Result<Option<References<'c>>> {
        changes::check_unique(self.pager, self.changes, self.catalog, table, &keys)?;
        self.add_changed(&mut keys.references, false);
        Ok(Some(keys.references))
    }

    fn add_changed(&mut self, references: &mut References<'c>, is_set: bool) {
        for (table, name, row, old) in references.take_changed_rows() {
            let changed = self.changed.entry((table, name, row));
            let changed = changed.or_insert(Changed {
                is_set,
                old,
                count: 0,
            });
            changed.count += 1;
        }
    }
}
