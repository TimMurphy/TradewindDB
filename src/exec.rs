//! Checks statements against the catalog and runs them.

use crate::catalog::{Catalog, Table};
use crate::changes::{self, Changes, KeyChanges, RowId};
use crate::error::{Error, Result};
use crate::expr;
use crate::lookup;
use crate::sql::ast::{Expr, Statement};
use crate::storage::btree;
use crate::storage::pager::Pager;
use crate::storage::row;
use crate::value::{DataType, Value};

/// What a statement produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryResult {
    /// A transaction was started.
    Begun,
    /// A transaction was committed.
    Committed,
    /// A transaction was rolled back.
    RolledBack,
    /// A table was created.
    Created,
    /// An index was created, and has all rows of its table.
    IndexCreated,
    /// An index was dropped.
    IndexDropped,
    /// This many rows were inserted.
    Inserted(u64),
    /// This many rows matched an `UPDATE`, whether or not their values changed.
    Updated(u64),
    /// This many rows were deleted.
    Deleted(u64),
    /// The rows a query found.
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
}

/// Runs a statement, and adds what it changes to `changes` and `catalog`. The
/// caller commits that, or rolls it back if the statement failed.
pub fn execute(
    pager: &mut Pager,
    catalog: &mut Catalog,
    changes: &mut Changes,
    statement: Statement,
) -> Result<QueryResult> {
    match statement {
        Statement::CreateTable {
            name,
            columns,
            keys,
        } => {
            catalog.create_table(pager, name, columns, keys)?;
            Ok(QueryResult::Created)
        }
        Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
        } => {
            catalog.create_index(pager, name, table, &columns, unique)?;
            Ok(QueryResult::IndexCreated)
        }
        Statement::DropIndex { name } => {
            catalog.drop_index(pager, &name)?;
            Ok(QueryResult::IndexDropped)
        }
        Statement::Insert {
            table,
            columns,
            rows,
        } => insert(pager, changes, catalog, &table, columns, rows),
        Statement::Select {
            columns,
            table,
            filter,
        } => select(pager, changes, catalog.table(&table)?, columns, filter),
        Statement::Update {
            table,
            changes: assignments,
            filter,
        } => update(pager, changes, catalog, &table, assignments, filter),
        Statement::Delete { table, filter } => delete(pager, changes, catalog, &table, filter),
    }
}

fn insert(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    columns: Option<Vec<String>>,
    rows: Vec<Vec<Expr>>,
) -> Result<QueryResult> {
    let table = catalog.table(table)?;
    // The index in the table of each value in VALUES.
    let targets = match columns {
        None => (0..table.columns.len()).collect(),
        Some(names) => {
            let mut targets = Vec::with_capacity(names.len());
            for name in &names {
                let index = table.column_index(name)?;
                if targets.contains(&index) {
                    return Err(Error::Semantic(format!("column '{name}' is listed twice")));
                }
                targets.push(index);
            }
            targets
        }
    };
    let count = rows.len() as u64;
    let mut keys = KeyChanges::default();
    for row in rows {
        let row = build_row(table, &targets, row)?;
        keys.add(table, None, Some(&row))?;
        changes.insert(table.id, row::encode(&row)?)?;
    }
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    Ok(QueryResult::Inserted(count))
}

/// Evaluates one row of VALUES and checks it against the table.
fn build_row(table: &Table, targets: &[usize], exprs: Vec<Expr>) -> Result<Vec<Value>> {
    if exprs.len() != targets.len() {
        return Err(Error::Semantic(format!(
            "expected {} values in each row, but found {}",
            targets.len(),
            exprs.len()
        )));
    }
    let no_columns = |name: &str| {
        Err(Error::Semantic(format!(
            "VALUES can't refer to a column, but found '{name}'"
        )))
    };
    let mut row = vec![Value::Null; table.columns.len()];
    for (&index, value) in targets.iter().zip(exprs) {
        let column = &table.columns[index];
        let user = format!("column '{}'", column.name);
        let value = expr::bind_as(value, column.data_type, &user, &no_columns)?;
        row[index] = expr::evaluate(&value, &[])?;
    }
    check_not_null(table, &row)?;
    Ok(row)
}

fn check_not_null(table: &Table, row: &[Value]) -> Result<()> {
    for (column, value) in table.columns.iter().zip(row) {
        if column.not_null && *value == Value::Null {
            return Err(Error::Constraint(format!(
                "column '{}' can't be NULL",
                column.name
            )));
        }
    }
    Ok(())
}

fn select(
    pager: &mut Pager,
    changes: &Changes,
    table: &Table,
    columns: Option<Vec<String>>,
    filter: Option<Expr>,
) -> Result<QueryResult> {
    let columns = columns.unwrap_or_else(|| table.columns.iter().map(|c| c.name.clone()).collect());
    let indexes = columns
        .iter()
        .map(|name| table.column_index(name))
        .collect::<Result<Vec<_>>>()?;
    let mut rows = Vec::new();
    scan(pager, changes, table, filter, |_, row| {
        rows.push(indexes.iter().map(|&i| row[i].clone()).collect());
        Ok(())
    })?;
    Ok(QueryResult::Rows { columns, rows })
}

fn update(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    assignments: Vec<(String, Expr)>,
    filter: Option<Expr>,
) -> Result<QueryResult> {
    let table = catalog.table(table)?;
    let mut bound: Vec<(usize, Expr<usize>)> = Vec::with_capacity(assignments.len());
    for (name, value) in assignments {
        let index = table.column_index(&name)?;
        if bound.iter().any(|&(i, _)| i == index) {
            return Err(Error::Semantic(format!("column '{name}' is set twice")));
        }
        let user = format!("column '{name}'");
        let data_type = table.columns[index].data_type;
        let value = expr::bind_as(value, data_type, &user, &|name| table.resolve(name))?;
        bound.push((index, value));
    }

    // Changed only after the scan, which reads `changes`.
    let (mut rows, mut keys) = (Vec::new(), KeyChanges::default());
    scan(pager, changes, table, filter, |id, row| {
        let mut new = row.to_vec();
        for (index, value) in &bound {
            new[*index] = expr::evaluate(value, row)?;
        }
        check_not_null(table, &new)?;
        keys.add(table, Some(row), Some(&new))?;
        let new = row::encode(&new)?;
        // Checked here so that rows that can't be stored don't pile up.
        btree::check_size(&new)?;
        rows.push((id, new));
        Ok(())
    })?;
    let ids: Vec<_> = rows.iter().map(|(id, _)| *id).collect();
    changes::claim(pager, table.id, &ids)?;
    let count = rows.len() as u64;
    for (id, row) in rows {
        changes.replace(table.id, id, row);
    }
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    Ok(QueryResult::Updated(count))
}

fn delete(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    filter: Option<Expr>,
) -> Result<QueryResult> {
    let table = catalog.table(table)?;
    let (mut ids, mut keys) = (Vec::new(), KeyChanges::default());
    scan(pager, changes, table, filter, |id, row| {
        ids.push(id);
        keys.add(table, Some(row), None)
    })?;
    changes::claim(pager, table.id, &ids)?;
    for &id in &ids {
        changes.remove(table.id, id);
    }
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    Ok(QueryResult::Deleted(ids.len() as u64))
}

/// Calls `found` with the id and values of each row that meets the condition.
/// Reads only some of the rows if an index helps to find them.
fn scan(
    pager: &mut Pager,
    changes: &Changes,
    table: &Table,
    filter: Option<Expr>,
    mut found: impl FnMut(RowId, &[Value]) -> Result<()>,
) -> Result<()> {
    let filter = filter
        .map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &|name| table.resolve(name)))
        .transpose()?;
    let lookup = filter
        .as_ref()
        .and_then(|filter| lookup::find(table, filter));
    changes::scan(pager, changes, table.id, lookup.as_ref(), |id, row| {
        check_stored_row(table, &row)?;
        if let Some(filter) = &filter
            && expr::truth(filter, &row)? != Some(true)
        {
            return Ok(());
        }
        found(id, &row)
    })
}

/// Makes sure that a row from the file fits its table.
fn check_stored_row(table: &Table, row: &[Value]) -> Result<()> {
    let fits = row.len() == table.columns.len()
        && table
            .columns
            .iter()
            .zip(row)
            .all(|(column, value)| match value.data_type() {
                Some(data_type) => data_type == column.data_type,
                None => !column.not_null,
            });
    if fits {
        Ok(())
    } else {
        Err(Error::corrupt(format!(
            "a row doesn't fit table '{}'",
            table.name
        )))
    }
}
