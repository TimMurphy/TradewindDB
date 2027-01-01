//! Checks statements against the catalog and runs them.

use crate::catalog::{self, Catalog, Table};
use crate::error::{Error, Result};
use crate::expr;
use crate::sql::ast::{Expr, Statement};
use crate::storage::btree::{self, Cursor};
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

/// Runs a statement. The caller commits its changes, or rolls them back if it
/// failed.
pub fn execute(
    pager: &mut Pager,
    catalog: &mut Catalog,
    statement: Statement,
) -> Result<QueryResult> {
    match statement {
        Statement::CreateTable { name, columns } => {
            catalog.create_table(pager, name, columns)?;
            Ok(QueryResult::Created)
        }
        Statement::Insert {
            table,
            columns,
            rows,
        } => insert(pager, catalog.table(&table)?, columns, rows),
        Statement::Select {
            columns,
            table,
            filter,
        } => select(pager, catalog.table(&table)?, columns, filter),
        Statement::Update {
            table,
            changes,
            filter,
        } => update(pager, catalog.table(&table)?, changes, filter),
        Statement::Delete { table, filter } => delete(pager, catalog.table(&table)?, filter),
    }
}

fn insert(
    pager: &mut Pager,
    table: &Table,
    columns: Option<Vec<String>>,
    rows: Vec<Vec<Expr>>,
) -> Result<QueryResult> {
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
    let rows = rows.into_iter().map(|row| build_row(table, &targets, row));
    catalog::append(pager, table.root, rows).map(QueryResult::Inserted)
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
    scan(pager, table, filter, |_, row| {
        rows.push(indexes.iter().map(|&i| row[i].clone()).collect());
        Ok(())
    })?;
    Ok(QueryResult::Rows { columns, rows })
}

fn update(
    pager: &mut Pager,
    table: &Table,
    changes: Vec<(String, Expr)>,
    filter: Option<Expr>,
) -> Result<QueryResult> {
    let mut bound: Vec<(usize, Expr<usize>)> = Vec::with_capacity(changes.len());
    for (name, value) in changes {
        let index = table.column_index(&name)?;
        if bound.iter().any(|&(i, _)| i == index) {
            return Err(Error::Semantic(format!("column '{name}' is set twice")));
        }
        let user = format!("column '{name}'");
        let data_type = table.columns[index].data_type;
        let value = expr::bind_as(value, data_type, &user, &|name| table.resolve(name))?;
        bound.push((index, value));
    }

    // Changed only after the scan, which needs the tree to stay as it is.
    let mut rows = Vec::new();
    scan(pager, table, filter, |key, row| {
        let mut new = row.to_vec();
        for (index, value) in &bound {
            new[*index] = expr::evaluate(value, row)?;
        }
        check_not_null(table, &new)?;
        let new = row::encode(&new)?;
        // Checked here so that rows that can't be stored don't pile up.
        btree::check_size(&new)?;
        rows.push((key, new));
        Ok(())
    })?;
    for (key, row) in &rows {
        btree::replace(pager, table.root, *key, row)?;
    }
    Ok(QueryResult::Updated(rows.len() as u64))
}

fn delete(pager: &mut Pager, table: &Table, filter: Option<Expr>) -> Result<QueryResult> {
    let mut keys = Vec::new();
    scan(pager, table, filter, |key, _| {
        keys.push(key);
        Ok(())
    })?;
    for &key in &keys {
        btree::remove(pager, table.root, key)?;
    }
    Ok(QueryResult::Deleted(keys.len() as u64))
}

/// Calls `found` with the key and values of each row that meets the condition.
fn scan(
    pager: &mut Pager,
    table: &Table,
    filter: Option<Expr>,
    mut found: impl FnMut(u64, &[Value]) -> Result<()>,
) -> Result<()> {
    let filter = filter
        .map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &|name| table.resolve(name)))
        .transpose()?;
    let mut cursor = Cursor::new(pager, table.root)?;
    while let Some((key, bytes)) = cursor.next(pager)? {
        let row = row::decode(bytes)?;
        check_stored_row(table, &row)?;
        if let Some(filter) = &filter
            && expr::truth(filter, &row)? != Some(true)
        {
            continue;
        }
        found(key, &row)?;
    }
    Ok(())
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
