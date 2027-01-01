//! Checks statements against the catalog and runs them.

use std::sync::Arc;

use crate::catalog::{Catalog, Index, Table};
use crate::changes::{self, Changes, KeyChanges, RowId};
use crate::error::{Error, Result};
use crate::expr;
use crate::nested;
use crate::number;
use crate::order;
use crate::prepared;
use crate::query::{self, Plan, Query, Read, Source};
use crate::scope::Scope;
use crate::sql::ast::{Alteration, Column, Expr, Identity, Item, Name, NewRows, Select, Statement};
use crate::storage::large::{NewField, NewRow};
use crate::storage::pager::Pager;
use crate::time::Timestamp;
use crate::value::{DataType, Exact, Value};

/// What a statement produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryResult {
    /// A transaction was started.
    Begun,
    /// A transaction was committed.
    Committed,
    /// A transaction was rolled back.
    RolledBack,
    /// A table was created, or is there already after `IF NOT EXISTS`.
    Created,
    /// A table was altered.
    Altered,
    /// An index was renamed.
    IndexAltered,
    /// A table was dropped, or isn't there after `IF EXISTS`.
    Dropped,
    /// An index was created, and has all rows of its table, or is there already
    /// after `IF NOT EXISTS`.
    IndexCreated,
    /// An index was dropped, or isn't there after `IF EXISTS`.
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
            if_missing,
        } => {
            for column in &columns {
                default_value(column, Timestamp::now())?;
            }
            if !if_missing || catalog.table(&name).is_err() {
                catalog.create_table(pager, name, columns, keys)?;
            }
            Ok(QueryResult::Created)
        }
        Statement::AlterTable { name, change } => {
            alter_table(pager, catalog, changes, &name, change)?;
            Ok(QueryResult::Altered)
        }
        Statement::AlterIndex { name, new_name } => {
            catalog.rename_index(pager, &name, new_name)?;
            Ok(QueryResult::IndexAltered)
        }
        Statement::DropTable { name, if_exists } => {
            if !if_exists || catalog.table(&name).is_ok() {
                changes.forget(catalog.drop_table(pager, &name)?);
            }
            Ok(QueryResult::Dropped)
        }
        Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_missing,
        } => {
            let index = catalog.index(&name).map(|(_, index)| index);
            if !if_missing || !index.is_some_and(Index::is_usable) {
                catalog.create_index(pager, name, table, &columns, unique)?;
            }
            Ok(QueryResult::IndexCreated)
        }
        Statement::DropIndex { name, if_exists } => {
            if !if_exists || catalog.index(&name).is_some() {
                catalog.drop_index(pager, &name)?;
            }
            Ok(QueryResult::IndexDropped)
        }
        Statement::Insert {
            table,
            columns,
            rows,
            overriding,
            now,
            returning,
        } => insert(
            pager, changes, catalog, &table, columns, rows, overriding, now, returning,
        ),
        Statement::Select(statement) => select(pager, changes, catalog, *statement),
        Statement::Update {
            table,
            changes: assignments,
            now,
            filter,
            returning,
        } => update(
            pager,
            changes,
            catalog,
            &table,
            assignments,
            now,
            filter,
            returning,
        ),
        Statement::Delete {
            table,
            filter,
            returning,
        } => delete(pager, changes, catalog, &table, filter, returning),
        Statement::Explain(statement) => {
            let source = &mut Source {
                pager,
                changes,
                catalog,
                is_sample: false,
            };
            explain(source, *statement)
        }
    }
}

/// Checks a statement like running it does, and says how that would work.
fn explain(source: &mut Source, statement: Statement) -> Result<QueryResult> {
    let catalog = source.catalog;
    let mut plan = Plan::default();
    match statement {
        Statement::Select(select) => {
            query::plan(source, *select)?
                .step
                .explain(source, &mut plan)?;
        }
        Statement::Insert {
            table,
            columns,
            rows,
            overriding,
            now,
            returning,
        } => {
            let table = catalog.table(&table)?;
            let targets = bind_targets(table, columns)?;
            check_identity(table, &targets, &rows, overriding)?;
            let defaults = defaults_for_rows(table, now, &targets, &rows)?;
            let returning = Returning::new(source, table, returning)?;
            let name = &table.name;
            let rows = match rows {
                NewRows::Values(rows) => rows,
                NewRows::Query(query) => {
                    let query = plan_new_rows(source, table, &targets, *query)?;
                    plan.add(format_args!("insert rows into table '{name}'"));
                    explain_values(&[], &returning, source, &mut plan)?;
                    query.step.explain(source, &mut plan)?;
                    return Ok(explained(plan));
                }
            };
            let count = rows.len();
            let mut values = Vec::new();
            for row in rows {
                values.extend(bind_row(source, table, &targets, &defaults, row)?);
            }
            let plural = if count == 1 { "" } else { "s" };
            plan.add(format_args!(
                "insert {count} row{plural} into table '{name}'"
            ));
            explain_values(&values, &returning, source, &mut plan)?;
        }
        Statement::Update {
            table,
            changes,
            now,
            filter,
            returning,
        } => {
            let table = catalog.table(&table)?;
            let values = bind_assignments(source, table, now, changes)?;
            let values: Vec<_> = values.into_iter().map(|(_, value)| value).collect();
            let returning = Returning::new(source, table, returning)?;
            plan.add(format_args!("change rows of table '{}'", table.name));
            explain_values(&values, &returning, source, &mut plan)?;
            read(source, table, filter, vec![false; table.columns.len()])?
                .explain(source, &mut plan)?;
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => {
            let table = catalog.table(&table)?;
            let returning = Returning::new(source, table, returning)?;
            plan.add(format_args!("delete rows of table '{}'", table.name));
            explain_values(&[], &returning, source, &mut plan)?;
            read(source, table, filter, vec![false; table.columns.len()])?
                .explain(source, &mut plan)?;
        }
        _ => unreachable!("the parser only allows the statements above"),
    }
    Ok(explained(plan))
}

fn explained(plan: Plan) -> QueryResult {
    let rows = plan.lines.into_iter().map(|line| vec![Value::Text(line)]);
    QueryResult::Rows {
        columns: vec!["plan".into()],
        rows: rows.collect(),
    }
}

/// Shows the subqueries in the values that a statement sets, and in `RETURNING`.
fn explain_values(
    values: &[Expr<usize>],
    returning: &Option<Returning>,
    source: &mut Source,
    plan: &mut Plan,
) -> Result<()> {
    let returned = returning.iter().flat_map(|returning| &returning.exprs);
    nested::explain(values.iter().chain(returned), source, plan)
}

/// What a statement gives back of the rows that it changes.
struct Returning {
    columns: Vec<String>,
    exprs: Vec<Expr<usize>>,
    rows: Vec<Vec<Value>>,
}

impl Returning {
    /// Returns `None` if there is no such clause.
    fn new(source: &mut Source, table: &Table, items: Vec<Item>) -> Result<Option<Returning>> {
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
                    let expr = nested::prepare(source, expr, &scope)?;
                    let (expr, _) = expr::bind(expr, &|name| scope.resolve(name))?;
                    returning.exprs.push(expr);
                    returning.columns.push(name);
                }
            }
        }
        Ok(Some(returning))
    }

    fn add(&mut self, source: &mut Source, row: &[Value]) -> Result<()> {
        let values = self.exprs.iter();
        let values = values.map(|expr| expr::evaluate(expr, row, source));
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

fn alter_table(
    pager: &mut Pager,
    catalog: &mut Catalog,
    changes: &Changes,
    table: &str,
    change: Alteration,
) -> Result<()> {
    match change {
        Alteration::Rename(name) => catalog.rename_table(pager, table, name),
        Alteration::RenameColumn(column, name) => {
            catalog.rename_column(pager, table, &column, name)
        }
        Alteration::AddColumn(mut column, keys) => {
            let value = default_value(&column, Timestamp::now())?;
            let problem = if column.identity.is_some() {
                Some("its numbers are assigned automatically")
            } else if !keys.is_empty() {
                Some("it is a key")
            } else if column.not_null && value == Value::Null {
                Some("it can't be NULL and has no default")
            } else {
                column.added = Some(value);
                None
            };
            if let Some(problem) = problem
                && changes.has_rows(pager, catalog.table(table)?)?
            {
                return Err(Error::Constraint(format!(
                    "column '{}' can't be added to a table that has rows, because {problem}",
                    column.name
                )));
            }
            catalog.add_column(pager, table, column, keys)
        }
        Alteration::DropColumn(column) => catalog.drop_column(pager, table, &column),
    }
}

/// What a column has without a value.
fn default_value(column: &Column, now: Timestamp) -> Result<Value> {
    let Some(default) = &column.default else {
        return Ok(Value::Null);
    };
    if nested::has_subquery(&default.expr) {
        return Err(Error::Semantic("DEFAULT can't have a query".into()));
    }
    let no_columns = |name: &Name| {
        Err(Error::Semantic(format!(
            "DEFAULT can't refer to a column, but found '{name}'"
        )))
    };
    let expr = prepared::insert_now(default.expr.clone(), now)?;
    let user = format!("column '{}'", column.name);
    let expr = expr::bind_as(expr, column.data_type, &user, &no_columns)?;
    number::widen(expr::evaluate(&expr, &[], &mut ())?, column.data_type)
}

/// A row with the defaults of the columns for which `is_used` says so. `now` is the
/// time of the statement, if it uses that elsewhere too.
fn defaults(
    table: &Table,
    now: Option<Timestamp>,
    is_used: impl Fn(usize) -> bool,
) -> Result<Vec<Value>> {
    let now = now.unwrap_or_else(Timestamp::now);
    let columns = table.columns.iter().enumerate();
    let values = columns.map(|(place, column)| match is_used(place) {
        true => default_value(column, now),
        false => Ok(Value::Null),
    });
    values.collect()
}

/// Makes sure that an `INSERT` doesn't give a column its numbers that only gets them
/// automatically.
fn check_identity(
    table: &Table,
    targets: &[usize],
    rows: &NewRows,
    overriding: bool,
) -> Result<()> {
    let Some(column) = table.identity().filter(|_| !overriding) else {
        return Ok(());
    };
    let Some(place) = targets.iter().position(|&target| target == column) else {
        return Ok(());
    };
    let has_values = match rows {
        NewRows::Values(rows) => {
            let mut values = rows.iter().filter_map(|row| row.get(place));
            values.any(|value| *value != Expr::Default)
        }
        NewRows::Query(_) => true,
    };
    match has_values {
        true => check_by_default(&table.columns[column]),
        false => Ok(()),
    }
}

fn check_by_default(column: &Column) -> Result<()> {
    if column.identity != Some(Identity::Always) {
        return Ok(());
    }
    Err(Error::Semantic(format!(
        "column '{}' is GENERATED ALWAYS, so it can only be set to DEFAULT",
        column.name
    )))
}

/// The defaults that an `INSERT` uses, for the columns without a value, and where
/// it says `DEFAULT`.
fn defaults_for_rows(
    table: &Table,
    now: Option<Timestamp>,
    targets: &[usize],
    rows: &NewRows,
) -> Result<Vec<Value>> {
    let mut is_used = vec![true; table.columns.len()];
    for (place, &column) in targets.iter().enumerate() {
        is_used[column] = match rows {
            NewRows::Values(rows) => {
                let mut values = rows.iter().map(|row| row.get(place));
                values.any(|value| value == Some(&Expr::Default))
            }
            NewRows::Query(_) => false,
        };
    }
    defaults(table, now, |place| is_used[place])
}

#[expect(
    clippy::too_many_arguments,
    reason = "they are the parts of a statement"
)]
fn insert(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    columns: Option<Vec<String>>,
    rows: NewRows,
    overriding: bool,
    now: Option<Timestamp>,
    returning: Vec<Item>,
) -> Result<QueryResult> {
    let table = catalog.table(table)?;
    let mut numbers = changes.take_numbers(table);
    let identity = table.identity();
    let source = &mut Source {
        pager,
        changes,
        catalog,
        is_sample: false,
    };
    let mut returning = Returning::new(source, table, returning)?;
    let targets = bind_targets(table, columns)?;
    check_identity(table, &targets, &rows, overriding)?;
    let defaults = defaults_for_rows(table, now, &targets, &rows)?;
    let place = identity.and_then(|column| targets.iter().position(|&target| target == column));
    let mut keys = KeyChanges::default();
    // Queries don't see any of the new rows, so these are added at the end.
    let mut encoded = Vec::new();
    let mut add = |source: &mut Source, mut row: Vec<Value>, has_number: bool| {
        if let Some(identity) = identity {
            match row[identity] {
                _ if !has_number => {
                    let number = numbers.next(source.pager, catalog, table)?;
                    row[identity] = Value::Integer(number);
                }
                Value::Integer(number) => numbers.add(number),
                _ => {}
            }
        }
        for (column, value) in row.iter().enumerate() {
            check_not_null(table, column, value)?;
        }
        keys.add(table, None, Some(&row))?;
        if let Some(returning) = &mut returning {
            returning.add(source, &row)?;
        }
        encoded.push(NewRow::new(row.iter().map(NewField::Value))?);
        Result::Ok(())
    };
    match rows {
        NewRows::Values(rows) => {
            for row in rows {
                source.pager.interrupter().check()?;
                let value = place.and_then(|place| row.get(place));
                let has_number = value.is_some_and(|value| *value != Expr::Default);
                let row = build_row(source, table, &targets, &defaults, row)?;
                add(source, row, has_number)?;
            }
        }
        NewRows::Query(query) => {
            let mut step = plan_new_rows(source, table, &targets, *query)?.step;
            while let Some(found) = step.next(source)? {
                let mut row = defaults.clone();
                for (&index, value) in targets.iter().zip(found) {
                    row[index] = number::widen(value, table.columns[index].data_type)?;
                }
                add(source, row, place.is_some())?;
            }
        }
    }
    source.pager.remove_temporary();
    let count = encoded.len() as u64;
    numbers.claim(pager, catalog, table)?;
    changes.put_numbers(table, numbers);
    for row in encoded {
        changes.insert(table.id, row);
    }
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    let result = QueryResult::Inserted(count);
    Ok(Returning::finish(returning, result))
}

/// The place in the table of each value in VALUES.
fn bind_targets(table: &Table, columns: Option<Vec<String>>) -> Result<Vec<usize>> {
    let Some(names) = columns else {
        let places = 0..table.columns.len();
        return Ok(places
            .filter(|&place| !table.columns[place].is_dropped())
            .collect());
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
fn bind_row(
    source: &mut Source,
    table: &Table,
    targets: &[usize],
    defaults: &[Value],
    exprs: Vec<Expr>,
) -> Result<Vec<Expr<usize>>> {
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
        let value = or_default(value, &defaults[index]);
        let value = nested::prepare(source, value, &Scope::default())?;
        expr::bind_as(value, column.data_type, &user, &no_columns)
    });
    values.collect()
}

/// Puts the default in place of `DEFAULT`.
fn or_default(value: Expr, default: &Value) -> Expr {
    match value {
        Expr::Default => Expr::Literal(Exact(default.clone())),
        value => value,
    }
}

/// Evaluates one row of VALUES and checks it against the table.
fn build_row(
    source: &mut Source,
    table: &Table,
    targets: &[usize],
    defaults: &[Value],
    exprs: Vec<Expr>,
) -> Result<Vec<Value>> {
    let values = bind_row(source, table, targets, defaults, exprs)?;
    let mut row = defaults.to_vec();
    for (&index, value) in targets.iter().zip(&values) {
        let value = expr::evaluate(value, &[], source)?;
        row[index] = number::widen(value, table.columns[index].data_type)?;
    }
    Ok(row)
}

/// Checks and plans the query that gives an `INSERT` its rows.
fn plan_new_rows(
    source: &mut Source,
    table: &Table,
    targets: &[usize],
    query: Select,
) -> Result<Query> {
    let query = query::plan(source, query)?;
    if query.types.len() != targets.len() {
        return Err(Error::Semantic(format!(
            "expected {} values in each row, but the query has {}",
            targets.len(),
            query.types.len()
        )));
    }
    for (&index, data_type) in targets.iter().zip(&query.types) {
        let column = &table.columns[index];
        let user = format!("column '{}'", column.name);
        expr::check_type(*data_type, column.data_type, &user)?;
    }
    Ok(query)
}

fn check_not_null(table: &Table, column: usize, value: &Value) -> Result<()> {
    let column = &table.columns[column];
    if column.not_null && *value == Value::Null {
        return Err(Error::Constraint(format!(
            "column '{}' can't be NULL",
            column.name
        )));
    }
    Ok(())
}

fn select(
    pager: &mut Pager,
    changes: &Changes,
    catalog: &Catalog,
    select: Select,
) -> Result<QueryResult> {
    let mut source = Source {
        pager,
        changes,
        catalog,
        is_sample: false,
    };
    let Query {
        columns, mut step, ..
    } = query::plan(&mut source, select)?;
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

#[expect(
    clippy::too_many_arguments,
    reason = "they are the parts of a statement"
)]
fn update(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &str,
    assignments: Vec<(String, Expr)>,
    now: Option<Timestamp>,
    filter: Option<Expr>,
    returning: Vec<Item>,
) -> Result<QueryResult> {
    let table = catalog.table(table)?;
    let mut numbers = changes.take_numbers(table);
    let identity = table.identity();
    let source = &mut Source {
        pager,
        changes,
        catalog,
        is_sample: false,
    };
    let mut returning = Returning::new(source, table, returning)?;
    let bound = bind_assignments(source, table, now, assignments)?;

    // Changed only after the scan, which reads `changes`.
    let (mut rows, mut keys) = (Vec::new(), KeyChanges::default());
    let mut used = used_columns(table, &returning);
    let mut is_set = vec![false; table.columns.len()];
    for (index, value) in &bound {
        is_set[*index] = true;
        expr::add_columns(value, &mut used);
    }
    scan(source, table, filter, used, |source, id, row, encoded| {
        let mut new = row.to_vec();
        for (index, value) in &bound {
            let value = match value {
                Expr::Default => Value::Integer(numbers.next(source.pager, catalog, table)?),
                value => expr::evaluate(value, row, source)?,
            };
            new[*index] = number::widen(value, table.columns[*index].data_type)?;
            if let Value::Integer(number) = new[*index]
                && identity == Some(*index)
            {
                numbers.add(number);
            }
            check_not_null(table, *index, &new[*index])?;
        }
        keys.add(table, Some(row), Some(&new))?;
        if let Some(returning) = &mut returning {
            returning.add(source, &new)?;
        }
        // What stays the same is taken as it is, which leaves large values where
        // they are.
        let fields = table.columns.iter().enumerate();
        let fields = fields.map(|(place, column)| match encoded.get(place) {
            _ if is_set[place] => NewField::Value(&new[place]),
            _ if column.is_dropped() => NewField::Value(&Value::Null),
            Some(field) => NewField::Encoded(field),
            None => NewField::Value(column.added.as_ref().unwrap_or(&Value::Null)),
        });
        rows.push((id, NewRow::new(fields)?));
        Ok(())
    })?;
    source.pager.remove_temporary();
    let ids: Vec<_> = rows.iter().map(|(id, _)| *id).collect();
    changes::claim(pager, catalog, table, &ids)?;
    let count = rows.len() as u64;
    numbers.claim(pager, catalog, table)?;
    changes.put_numbers(table, numbers);
    for (id, row) in rows {
        changes.replace(table.id, id, row)?;
    }
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    let result = QueryResult::Updated(count);
    Ok(Returning::finish(returning, result))
}

/// The place in the table of each column that an UPDATE sets, and its new value.
/// That is only `DEFAULT` for a number that each row gets automatically.
fn bind_assignments(
    source: &mut Source,
    table: &Table,
    now: Option<Timestamp>,
    assignments: Vec<(String, Expr)>,
) -> Result<Vec<(usize, Expr<usize>)>> {
    let scope = Scope::of_table(table);
    let defaults = defaults(table, now, |place| {
        let mut changes = assignments.iter();
        let column = &table.columns[place].name;
        changes.any(|(name, value)| *value == Expr::Default && name == column)
    })?;
    let mut bound: Vec<(usize, Expr<usize>)> = Vec::with_capacity(assignments.len());
    for (name, value) in assignments {
        let index = table.column_index(&name)?;
        if bound.iter().any(|&(i, _)| i == index) {
            return Err(Error::Semantic(format!("column '{name}' is set twice")));
        }
        let user = format!("column '{name}'");
        let column = &table.columns[index];
        let data_type = column.data_type;
        if column.identity.is_some() {
            if value == Expr::Default {
                bound.push((index, Expr::Default));
                continue;
            }
            check_by_default(column)?;
        }
        let value = or_default(value, &defaults[index]);
        let value = nested::prepare(source, value, &scope)?;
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
    let source = &mut Source {
        pager,
        changes,
        catalog,
        is_sample: false,
    };
    let mut returning = Returning::new(source, table, returning)?;
    let (mut ids, mut keys) = (Vec::new(), KeyChanges::default());
    let used = used_columns(table, &returning);
    scan(source, table, filter, used, |source, id, row, _| {
        ids.push(id);
        if let Some(returning) = &mut returning {
            returning.add(source, row)?;
        }
        keys.add(table, Some(row), None)
    })?;
    source.pager.remove_temporary();
    changes::claim(pager, catalog, table, &ids)?;
    for &id in &ids {
        changes.remove(table.id, id)?;
    }
    changes::check_unique(pager, changes, catalog, table, &keys)?;
    let result = QueryResult::Deleted(ids.len() as u64);
    Ok(Returning::finish(returning, result))
}

/// The columns of changed rows that are needed for the indexes, and for what the
/// statement gives back.
fn used_columns(table: &Table, returning: &Option<Returning>) -> Vec<bool> {
    let usable = table.indexes.iter().filter(|index| index.is_usable());
    let mut used = table.columns_in(usable.map(|index| &index.columns[..]));
    for expr in returning.iter().flat_map(|returning| &returning.exprs) {
        expr::add_columns(expr, &mut used);
    }
    used
}

/// Calls `found` with each row that meets the condition: its id, its values, of
/// which only those that are used or in the condition are there, and all of them
/// as they are encoded.
fn scan(
    source: &mut Source,
    table: &Arc<Table>,
    filter: Option<Expr>,
    used: Vec<bool>,
    mut found: impl FnMut(&mut Source, RowId, &[Value], &[&[u8]]) -> Result<()>,
) -> Result<()> {
    let mut read = read(source, table, filter, used)?;
    read.keep_encoded();
    while let Some((id, row)) = read.next_with_id(source)? {
        found(source, id, &row, &read.encoded()?)?;
    }
    Ok(())
}

/// Reads the rows that an UPDATE or DELETE is about.
fn read(
    source: &mut Source,
    table: &Arc<Table>,
    filter: Option<Expr>,
    used: Vec<bool>,
) -> Result<Read> {
    let scope = Scope::of_table(table);
    let filter = filter.map(|filter| nested::prepare(source, filter, &scope));
    let filter = filter.transpose()?;
    let resolve = |name: &Name| scope.resolve(name);
    let filter = filter.map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &resolve));
    Ok(Read::new(
        table,
        filter.transpose()?.map(order::cheap_first),
        used.into(),
    ))
}
