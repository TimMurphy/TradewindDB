//! Checks statements against the catalog and runs them.

use crate::catalog::{self, Catalog, Table};
use crate::error::{Error, Result};
use crate::expr;
use crate::sql::ast::{Expr, Statement};
use crate::storage::btree::Cursor;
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
    for (column, value) in table.columns.iter().zip(&row) {
        if column.not_null && *value == Value::Null {
            return Err(Error::Constraint(format!(
                "column '{}' can't be NULL",
                column.name
            )));
        }
    }
    Ok(row)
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
    let resolve = |name: &str| {
        let index = table.column_index(name)?;
        Ok((index, table.columns[index].data_type))
    };
    let filter = filter
        .map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &resolve))
        .transpose()?;

    let mut rows = Vec::new();
    let mut cursor = Cursor::new(pager, table.root)?;
    while let Some((_, bytes)) = cursor.next(pager)? {
        let row = row::decode(bytes)?;
        check_stored_row(table, &row)?;
        if let Some(filter) = &filter
            && expr::truth(filter, &row)? != Some(true)
        {
            continue;
        }
        rows.push(indexes.iter().map(|&i| row[i].clone()).collect());
    }
    Ok(QueryResult::Rows { columns, rows })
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
