//! Checks statements against the catalog and runs them.

use std::sync::Arc;

use crate::catalog::{Catalog, Table};
use crate::changes::{self, Changes, KeyChanges, RowId};
use crate::error::{Error, Result};
use crate::expr;
use crate::query::{self, Plan, Query, Read, Source};
use crate::scope::Scope;
use crate::sql::ast::{Expr, Item, Name, Select, Statement};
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
    /// The rows that a query found, or what `RETURNING` gives back.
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
            returning,
        } => insert(pager, changes, catalog, &table, columns, rows, returning),
        Statement::Select(statement) => select(pager, changes, catalog, *statement),
        Statement::Update {
            table,
            changes: assignments,
            filter,
            returning,
        } => update(
            pager,
            changes,
            catalog,
            &table,
            assignments,
            filter,
            returning,
        ),
        Statement::Delete {
            table,
            filter,
            returning,
        } => delete(pager, changes, catalog, &table, filter, returning),
        Statement::Explain(statement) => {
            explain(&mut Source { pager, changes }, catalog, *statement)
        }
    }
}

/// Checks a statement like running it does, and says how that would work.
fn explain(source: &mut Source, catalog: &Catalog, statement: Statement) -> Result<QueryResult> {
    let mut plan = Plan::default();
    match statement {
        Statement::Select(select) => {
            query::plan(source, catalog, *select)?
                .step
                .explain(source, &mut plan)?;
        }
        Statement::Insert {
            table,
            columns,
            rows,
            returning,
        } => {
            let table = catalog.table(&table)?;
            let targets = bind_targets(table, columns)?;
            Returning::new(table, returning)?;
            let (count, name) = (rows.len(), &table.name);
            for row in rows {
                bind_row(table, &targets, row)?;
            }
            let plural = if count == 1 { "" } else { "s" };
            plan.add(format_args!(
                "insert {count} row{plural} into table '{name}'"
            ));
        }
        Statement::Update {
            table,
            changes,
            filter,
            returning,
        } => {
            let table = catalog.table(&table)?;
            bind_assignments(table, changes)?;
            Returning::new(table, returning)?;
            plan.add(format_args!("change rows of table '{}'", table.name));
            read(table, filter)?.explain(source, &mut plan)?;
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let table = catalog.table(&table)?;
            Returning::new(table, returning)?;
            plan.add(format_args!("delete rows of table '{}'", table.name));
            read(table, filter)?.explain(source, &mut plan)?;
        }
        _ => unreachable!("the parser only allows the statements above"),
    }
    let rows = plan.lines.into_iter().map(|line| vec![Value::Text(line)]);
    Ok(QueryResult::Rows {
        columns: vec!["plan".into()],
        rows: rows.collect(),
    })
}

/// What a statement gives back of the rows that it changes.
struct Returning {
    columns: Vec<String>,
    exprs: Vec<Expr<usize>>,
    rows: Vec<Vec<Value>>,
}

impl Returning {
    /// Returns `None` if there is no such clause.
    fn new(table: &Table, items: Vec<Item>) -> Result<Option<Returning>> {
        if items.is_empty() {
            return Ok(None);
        }
        let mut returning = Returning {
            columns: Vec::new(),
            exprs: Vec::new(),
            rows: Vec::new(),
        };
        let scope = Scope::of_table(table);
        for item in items {
            match item {
                Item::All(name) => {
                    for (place, name) in scope.all(name.as_deref())? {
                        returning.exprs.push(Expr::Column(place));
                        returning.columns.push(name.to_string());
                    }
                }
                Item::Expr(expr, name) => {
                    let (expr, _) = expr::bind(expr, &|name| scope.resolve(name))?;
                    returning.exprs.push(expr);
                    returning.columns.push(name);
                }
            }
        }
        Ok(Some(returning))
    }

    fn add(&mut self, row: &[Value]) -> Result<()> {
        let values = self.exprs.iter().map(|expr| expr::evaluate(expr, row));
        self.rows.push(values.collect::<Result<_>>()?);
        Ok(())
    }

    /// The result of a statement, which is `otherwise` without the clause.
    fn finish(returning: Option<Returning>, otherwise: QueryResult) -> QueryResult {
        match returning {
            Some(Returning { columns, rows, .. }) => QueryResult::Rows { columns, rows },
            None => otherwise,
        }
    }
}

fn insert(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    columns: Option<Vec<String>>,
    rows: Vec<Vec<Expr>>,
    returning: Vec<Item>,
) -> Result<QueryResult> {
    let table = catalog.table(table)?;
    let mut returning = Returning::new(table, returning)?;
    let targets = bind_targets(table, columns)?;
    let count = rows.len() as u64;
    let mut keys = KeyChanges::default();
    for row in rows {
        pager.interrupter().check()?;
        let row = build_row(table, &targets, row)?;
        keys.add(table, None, Some(&row))?;
        if let Some(returning) = &mut returning {
            returning.add(&row)?;
        }
        changes.insert(table.id, row::encode(&row)?)?;
    }
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    let result = QueryResult::Inserted(count);
    Ok(Returning::finish(returning, result))
}

/// The place in the table of each value in VALUES.
fn bind_targets(table: &Table, columns: Option<Vec<String>>) -> Result<Vec<usize>> {
    let Some(names) = columns else {
        return Ok((0..table.columns.len()).collect());
    };
    let mut targets = Vec::with_capacity(names.len());
    for name in &names {
        let index = table.column_index(name)?;
        if targets.contains(&index) {
            return Err(Error::Semantic(format!("column '{name}' is listed twice")));
        }
        targets.push(index);
    }
    Ok(targets)
}

/// Checks the names and types in one row of VALUES.
fn bind_row(table: &Table, targets: &[usize], exprs: Vec<Expr>) -> Result<Vec<Expr<usize>>> {
    if exprs.len() != targets.len() {
        return Err(Error::Semantic(format!(
            "expected {} values in each row, but found {}",
            targets.len(),
            exprs.len()
        )));
    }
    let no_columns = |name: &Name| {
        Err(Error::Semantic(format!(
            "VALUES can't refer to a column, but found '{name}'"
        )))
    };
    let values = targets.iter().zip(exprs).map(|(&index, value)| {
        let column = &table.columns[index];
        let user = format!("column '{}'", column.name);
        expr::bind_as(value, column.data_type, &user, &no_columns)
    });
    values.collect()
}

/// Evaluates one row of VALUES and checks it against the table.
fn build_row(table: &Table, targets: &[usize], exprs: Vec<Expr>) -> Result<Vec<Value>> {
    let values = bind_row(table, targets, exprs)?;
    let mut row = vec![Value::Null; table.columns.len()];
    for (&index, value) in targets.iter().zip(&values) {
        row[index] = expr::evaluate(value, &[])?;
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
    catalog: &Catalog,
    select: Select,
) -> Result<QueryResult> {
    let mut source = Source { pager, changes };
    let Query { columns, mut step } = query::plan(&mut source, catalog, select)?;
    let mut rows = Vec::new();
    let result = loop {
        match step.next(&mut source) {
            Ok(Some(row)) => rows.push(row),
            Ok(None) => break Ok(QueryResult::Rows { columns, rows }),
            Err(e) => break Err(e),
        }
    };
    pager.remove_temporary();
    result
}

fn update(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    assignments: Vec<(String, Expr)>,
    filter: Option<Expr>,
    returning: Vec<Item>,
) -> Result<QueryResult> {
    let table = catalog.table(table)?;
    let mut returning = Returning::new(table, returning)?;
    let bound = bind_assignments(table, assignments)?;

    // Changed only after the scan, which reads `changes`.
    let (mut rows, mut keys) = (Vec::new(), KeyChanges::default());
    scan(pager, changes, table, filter, |id, row| {
        let mut new = row.to_vec();
        for (index, value) in &bound {
            new[*index] = expr::evaluate(value, row)?;
        }
        check_not_null(table, &new)?;
        keys.add(table, Some(row), Some(&new))?;
        if let Some(returning) = &mut returning {
            returning.add(&new)?;
        }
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
    let result = QueryResult::Updated(count);
    Ok(Returning::finish(returning, result))
}

/// The place in the table of each column that an UPDATE sets, and its new value.
fn bind_assignments(
    table: &Table,
    assignments: Vec<(String, Expr)>,
) -> Result<Vec<(usize, Expr<usize>)>> {
    let scope = Scope::of_table(table);
    let mut bound: Vec<(usize, Expr<usize>)> = Vec::with_capacity(assignments.len());
    for (name, value) in assignments {
        let index = table.column_index(&name)?;
        if bound.iter().any(|&(i, _)| i == index) {
            return Err(Error::Semantic(format!("column '{name}' is set twice")));
        }
        let user = format!("column '{name}'");
        let data_type = table.columns[index].data_type;
        let value = expr::bind_as(value, data_type, &user, &|name| scope.resolve(name))?;
        bound.push((index, value));
    }
    Ok(bound)
}

fn delete(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    filter: Option<Expr>,
    returning: Vec<Item>,
) -> Result<QueryResult> {
    let table = catalog.table(table)?;
    let mut returning = Returning::new(table, returning)?;
    let (mut ids, mut keys) = (Vec::new(), KeyChanges::default());
    scan(pager, changes, table, filter, |id, row| {
        ids.push(id);
        if let Some(returning) = &mut returning {
            returning.add(row)?;
        }
        keys.add(table, Some(row), None)
    })?;
    changes::claim(pager, table.id, &ids)?;
    for &id in &ids {
        changes.remove(table.id, id);
    }
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    let result = QueryResult::Deleted(ids.len() as u64);
    Ok(Returning::finish(returning, result))
}

/// Calls `found` with the id and values of each row that meets the condition.
fn scan(
    pager: &mut Pager,
    changes: &Changes,
    table: &Arc<Table>,
    filter: Option<Expr>,
    mut found: impl FnMut(RowId, &[Value]) -> Result<()>,
) -> Result<()> {
    let mut read = read(table, filter)?;
    let mut source = Source { pager, changes };
    while let Some((id, row)) = read.next_with_id(&mut source)? {
        found(id, &row)?;
    }
    Ok(())
}

/// Reads the rows that an UPDATE or DELETE is about.
fn read(table: &Arc<Table>, filter: Option<Expr>) -> Result<Read> {
    let scope = Scope::of_table(table);
    let resolve = |name: &Name| scope.resolve(name);
    let filter = filter.map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &resolve));
    Ok(Read::new(table, filter.transpose()?))
}
