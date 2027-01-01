//! The rules that the rows of a table have to follow.

use crate::catalog::{Catalog, Check, Table};
use crate::changes::{Changes, Columns, Scan};
use crate::error::{Error, Result};
use crate::expr;
use crate::foreign::Reference;
use crate::nested;
use crate::prepared;
use crate::query::Source;
use crate::scope::Scope;
use crate::sql::ast::Expr;
use crate::storage::pager::Pager;
use crate::time::Timestamp;
use crate::value::{DataType, Value};

/// The `CHECK`s of a table that a statement can break.
pub struct Checks<'t> {
    table: &'t Table,
    checks: Vec<(&'t Check, Expr<usize>)>,
}

impl Checks<'_> {
    /// Those that use one of the columns for which `is_set` says so, or none at
    /// all. Fails if one of them makes no sense. `now` is the time of the statement.
    pub fn new(
        table: &Table,
        now: Timestamp,
        is_set: impl Fn(usize) -> bool,
    ) -> Result<Checks<'_>> {
        let mut checks = Checks::of(table, table.checks.iter(), now)?;
        checks.checks.retain(|(_, expr)| {
            let used = columns_in(table, expr);
            let mut used = used.iter().enumerate().filter(|(_, used)| **used);
            used.clone().next().is_none() || used.any(|(place, _)| is_set(place))
        });
        Ok(checks)
    }

    /// Only these of the table.
    fn of<'t>(
        table: &'t Table,
        all: impl Iterator<Item = &'t Check>,
        now: Timestamp,
    ) -> Result<Checks<'t>> {
        let scope = Scope::of_table(table);
        let mut checks = Vec::new();
        for check in all {
            let expr = check.condition.expr.clone();
            if nested::has_subquery(&expr) {
                return Err(Error::Semantic("CHECK can't have a query".into()));
            }
            let expr = prepared::insert_now(expr, now)?;
            let resolve = |name: &_| scope.resolve(name);
            let expr = expr::bind_as(expr, DataType::Boolean, "CHECK", &resolve)?;
            checks.push((check, expr));
        }
        Ok(Checks { table, checks })
    }

    /// Marks the columns that they use.
    pub fn add_columns(&self, columns: &mut [bool]) {
        for (_, expr) in &self.checks {
            expr::add_columns(expr, columns);
        }
    }

    /// Fails if one of them isn't true for a new or changed row. It doesn't count if
    /// it is unknown.
    pub fn test(&self, row: &[Value]) -> Result<()> {
        for (check, expr) in &self.checks {
            if expr::truth(expr, row, &mut ())? == Some(false) {
                return Err(Error::Constraint(format!(
                    "a row of table '{}' breaks the rule '{}': CHECK ({})",
                    self.table.name, check.name, check.condition.sql
                )));
            }
        }
        Ok(())
    }
}

fn columns_in(table: &Table, expr: &Expr<usize>) -> Vec<bool> {
    let mut used = vec![false; table.columns.len()];
    expr::add_columns(expr, &mut used);
    used
}

/// Checks the rules that the transaction has added to a table for all of its rows.
/// Those from before the transaction have the first `count` columns.
pub fn check_rows(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    count: usize,
) -> Result<()> {
    let table = catalog.table(table)?;
    let source = &mut Source {
        pager,
        changes,
        catalog,
        is_sample: false,
    };
    check(source, table, count, false)
}

/// Checks the rules that the transaction has added once more, because of what others
/// have committed since the snapshot. This is for the newest version of the file,
/// which the commit is going to change, and has to happen before it does that.
/// `newest` has its definitions, if they aren't those of the snapshot.
pub fn check_new(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    newest: Option<&Catalog>,
) -> Result<()> {
    for (table, count) in catalog.with_new_rules() {
        // Somebody else may have added its first large value.
        let mut table = table.clone();
        if let Some(newest) = newest.and_then(|newest| newest.table_with_id(table.id)) {
            table.values = newest.values;
        }
        let source = &mut Source {
            pager,
            changes,
            catalog,
            is_sample: false,
        };
        check(source, &table, count, true).map_err(|e| match e {
            Error::Constraint(_) => Error::Conflict(
                "another transaction has changed rows that a new rule is about".into(),
            ),
            e => e,
        })?;
    }
    Ok(())
}

/// Does that for one table. `again` says that the rules were right for the snapshot.
fn check(source: &mut Source, table: &Table, count: usize, again: bool) -> Result<()> {
    let checks = Checks::of(table, table.new_checks(), Timestamp::now())?;
    let keys = table.new_foreign_keys();
    let keys = keys.filter_map(|key| Reference::new(source.catalog, table, key));
    // What is only about new columns is the same for all rows that the transaction
    // hasn't changed.
    let is_old = |used: &[bool]| used.iter().take(count).any(|used| *used);
    let (old_checks, new_checks): (Vec<_>, _) = { checks.checks }
        .into_iter()
        .partition(|(_, expr)| is_old(&columns_in(table, expr)));
    let (old_keys, new_keys): (Vec<_>, Vec<_>) =
        keys.partition(|reference| reference.key.columns.iter().any(|&place| place < count));

    let checks = |checks| Checks { table, checks };
    let (old_checks, new_checks) = (checks(old_checks), checks(new_checks));
    // When it is checked again, only rows in the file count here.
    if !again || Changes::default().has_rows(source.pager, table)? {
        let columns = table.columns.iter().enumerate();
        let row = columns.map(|(place, column)| match place < count {
            true => Value::Null,
            false => column.added.clone().unwrap_or(Value::Null),
        });
        let row: Vec<_> = row.collect();
        new_checks.test(&row)?;
        for reference in &new_keys {
            reference.test(source, &reference.finder()?, &row)?;
        }
    }
    // The transaction has checked its own rows when it changed them, but somebody else
    // may have removed what they refer to.
    if again && !new_keys.is_empty() {
        check_all(source, table, &checks(Vec::new()), &new_keys, true)?;
    }
    if !old_checks.checks.is_empty() || !old_keys.is_empty() {
        check_all(source, table, &old_checks, &old_keys, false)?;
    }
    Ok(())
}

/// Checks these rules for all rows of a table, or only those that the transaction has
/// changed.
fn check_all(
    source: &mut Source,
    table: &Table,
    checks: &Checks,
    keys: &[Reference],
    only_changed: bool,
) -> Result<()> {
    let mut columns = table.columns_in(keys.iter().map(|reference| &reference.key.columns[..]));
    checks.add_columns(&mut columns);
    let columns = Columns {
        first: columns.clone(),
        all: columns,
    };
    let keys = keys.iter().map(|key| Ok((key, key.finder()?)));
    let keys: Vec<_> = keys.collect::<Result<_>>()?;
    let mut scan = Scan::new(table, columns, None);
    if only_changed {
        scan.only_changed();
    }
    while let Some((_, row)) = scan.next(source.pager, source.changes)? {
        source.pager.interrupter().check()?;
        checks.test(&row)?;
        for (reference, finder) in &keys {
            reference.test(source, finder, &row)?;
        }
    }
    Ok(())
}
