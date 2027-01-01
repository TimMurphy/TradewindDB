//! Checks statements against the catalog and runs them.

use std::collections::HashSet;
use std::sync::Arc;

use crate::actions;
use crate::catalog::{Catalog, Index, Table};
use crate::changes::{self, Changes, Columns, KeyChanges, KeyFinder, RowId, Scan};
use crate::error::{Error, Result};
use crate::expr;
use crate::identity::Numbers;
use crate::nested;
use crate::number;
use crate::order;
use crate::prepared;
use crate::query::{self, Plan, Query, Read, Source};
use crate::rules::{self, Checks};
use crate::scope::{Scope, columns_of};
use crate::sql::ast::{
    Alteration, Assignments, Column, Expr, Identity, Insert, Item, Name, NewRows, OnConflict,
    Select, Statement,
};
use crate::storage::large::{NewField, NewRow};
use crate::storage::pager::Pager;
use crate::time::Timestamp;
use crate::value::{DataType, Exact, Value};
use crate::views;

/// What a statement produced. Later versions can have more of these.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueryResult {
    /// A transaction was started.
    Begun,
    /// A transaction was committed.
    Committed,
    /// A transaction was rolled back.
    RolledBack,
    /// A table was created, or is there already after `IF NOT EXISTS`.
    TableCreated,
    /// A table was altered.
    TableAltered,
    /// An index was renamed.
    IndexAltered,
    /// A table was dropped, or isn't there after `IF EXISTS`.
    TableDropped,
    /// An index was created, and has all rows of its table, or is there already
    /// after `IF NOT EXISTS`.
    IndexCreated,
    /// An index was dropped, or isn't there after `IF EXISTS`.
    IndexDropped,
    /// An index, or all of a table, were built again.
    Reindexed,
    /// A view was created, or is there already after `IF NOT EXISTS`.
    ViewCreated,
    /// A view was dropped, or isn't there after `IF EXISTS`.
    ViewDropped,
    /// This many rows were inserted.
    Inserted(u64),
    /// This many rows matched an `UPDATE`, whether or not their values changed.
    Updated(u64),
    /// This many rows were deleted.
    Deleted(u64),
    /// The rows that a query found, or what `RETURNING` gives back.
    Rows {
        /// The names of the columns.
        columns: Vec<String>,
        /// The values of each row, in the order of the columns.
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
    match prepared::insert_views(statement, catalog)? {
        Statement::CreateTable {
            name,
            columns,
            rules,
            if_missing,
        } => {
            for column in &columns {
                default_value(column, Timestamp::now())?;
            }
            if !if_missing || !catalog.has_table(&name) {
                let last_number = rules.last_number;
                catalog.create_table(pager, name.clone(), columns, rules)?;
                start_numbers(changes, catalog.table(&name)?, last_number);
            }
            Ok(QueryResult::TableCreated)
        }
        Statement::AlterTable { name, change } => {
            alter_table(pager, catalog, changes, &name, change)?;
            Ok(QueryResult::TableAltered)
        }
        Statement::AlterIndex { name, new_name } => {
            catalog.rename_index(pager, &name, new_name)?;
            Ok(QueryResult::IndexAltered)
        }
        Statement::DropTable { name, if_exists } => {
            if !if_exists || catalog.has_table(&name) || catalog.view(&name).is_some() {
                changes.forget(catalog.drop_table(pager, &name)?);
            }
            Ok(QueryResult::TableDropped)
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
        Statement::Rebuild(number) => {
            catalog.rebuild_index(pager, number)?;
            Ok(QueryResult::Reindexed)
        }
        Statement::Reindex { .. } => unreachable!("this runs as several statements"),
        Statement::CreateView {
            name,
            sql,
            if_missing,
        } => {
            if !if_missing || catalog.view(&name).is_none() {
                views::create(pager, catalog, changes, name, sql)?;
            }
            Ok(QueryResult::ViewCreated)
        }
        Statement::DropView { name, if_exists } => {
            if !if_exists || catalog.view(&name).is_some() || catalog.has_table(&name) {
                catalog.drop_view(pager, &name)?;
            }
            Ok(QueryResult::ViewDropped)
        }
        Statement::Insert(statement) => insert(pager, changes, catalog, statement),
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
        Statement::Insert(statement) => explain_insert(source, statement, &mut plan)?,
        Statement::Update {
            table,
            changes,
            now,
            filter,
            returning,
        } => {
            let table = catalog.table(&table)?;
            let scope = Scope::of_table(table);
            let now = now.unwrap_or_else(Timestamp::now);
            let values = bind_assignments(source, table, &scope, now, changes)?;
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

fn explain_insert(source: &mut Source, statement: Insert, plan: &mut Plan) -> Result<()> {
    let Insert {
        table,
        columns,
        rows,
        overriding,
        conflict,
        now,
        returning,
    } = statement;
    let table = source.catalog.table(&table)?;
    let now = now.unwrap_or_else(Timestamp::now);
    let targets = bind_targets(table, columns)?;
    check_identity(table, &targets, &rows, overriding)?;
    let defaults = defaults_for_rows(table, now, &targets, &rows)?;
    let conflict = conflict.map(|conflict| Conflict::new(source, table, *conflict, now));
    let conflict = conflict.transpose()?;
    let returning = Returning::new(source, table, returning)?;
    let (mut values, mut query) = (Vec::new(), None);
    let what = match rows {
        NewRows::Values(rows) => {
            let count = rows.len();
            for row in rows {
                values.extend(bind_row(source, table, &targets, &defaults, row)?);
            }
            let plural = if count == 1 { "" } else { "s" };
            format!("{count} row{plural}")
        }
        NewRows::Query(select) => {
            query = Some(plan_new_rows(source, table, &targets, *select)?);
            "rows".into()
        }
    };
    plan.add(format_args!("insert {what} into table '{}'", table.name));
    if let Some(conflict) = conflict {
        let what = match conflict.update {
            Some(_) => "change",
            None => "keep",
        };
        plan.add(format_args!("{what} those whose key is there already"));
        if let Some((changes, filter)) = conflict.update {
            values.extend(changes.into_iter().map(|(_, value)| value));
            values.extend(filter);
        }
    }
    explain_values(&values, &returning, source, plan)?;
    match query {
        Some(query) => query.step.explain(source, plan),
        None => Ok(()),
    }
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
pub struct Returning {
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
    changes: &mut Changes,
    table: &str,
    change: Alteration,
) -> Result<()> {
    let now = Timestamp::now();
    match change {
        Alteration::Rename(name) => catalog.rename_table(pager, table, name),
        Alteration::RenameColumn(column, name) => {
            catalog.rename_column(pager, table, &column, name)
        }
        Alteration::AddColumn(mut column, rules) => {
            let value = default_value(&column, now)?;
            let problem = if column.identity.is_some() {
                Some("its numbers are assigned automatically")
            } else if !rules.keys.is_empty() {
                Some("it is a key")
            } else if column.not_null && value == Value::Null {
                Some("it can't be NULL and has no default")
            } else {
                column.added = Some(value);
                None
            };
            let has_rows = changes.has_rows(pager, catalog.table(table)?)?;
            if let Some(problem) = problem
                && has_rows
            {
                return Err(Error::Constraint(format!(
                    "column '{}' can't be added to a table that has rows, because {problem}",
                    column.name
                )));
            }
            let count = catalog.table(table)?.columns.len();
            let has_rules = !rules.checks.is_empty() || !rules.foreign_keys.is_empty();
            let last_number = rules.last_number;
            catalog.add_column(pager, table, column, rules)?;
            start_numbers(changes, catalog.table(table)?, last_number);
            match has_rows && has_rules {
                true => rules::check_rows(pager, changes, catalog, table, count),
                false => Ok(()),
            }
        }
        Alteration::AddRule(rules) => {
            catalog.add_rules(pager, table, rules)?;
            let count = catalog.table(table)?.columns.len();
            rules::check_rows(pager, changes, catalog, table, count)
        }
        Alteration::DropRule(name) => catalog.drop_rule(pager, table, &name),
        Alteration::DropColumn(column) => catalog.drop_column(pager, table, &column),
    }
}

/// Makes the numbers that a new column gets automatically begin after this one.
fn start_numbers(changes: &mut Changes, table: &Table, last: Option<i64>) {
    if let Some(last) = last {
        let mut numbers = Numbers::default();
        numbers.add(last);
        changes.put_numbers(table, numbers);
    }
}

/// What a column has without a value.
pub fn default_value(column: &Column, now: Timestamp) -> Result<Value> {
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
/// time of the statement.
fn defaults(table: &Table, now: Timestamp, is_used: impl Fn(usize) -> bool) -> Result<Vec<Value>> {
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
    now: Timestamp,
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

/// The rows that an `INSERT` adds.
struct Inserter<'t> {
    table: &'t Table,
    numbers: Numbers,
    checks: Checks<'t>,
    keys: KeyChanges<'t>,
    returning: Option<Returning>,
    /// Queries don't see any of the new rows, so these are added at the end.
    rows: Vec<NewRow>,
    /// Whether rows are only inserted once all of them are complete.
    waits: bool,
    /// The numbers that the statement gives such rows, and the others can't get.
    given: HashSet<i64>,
}

impl Inserter<'_> {
    /// Gives a row its number, unless it `has_number`, and checks it.
    fn complete(&mut self, source: &mut Source, row: &mut [Value], has_number: bool) -> Result<()> {
        match self.table.identity() {
            Some(identity) if !has_number => {
                let number = loop {
                    let (pager, catalog) = (&mut *source.pager, source.catalog);
                    let number = self.numbers.next(pager, catalog, self.table)?;
                    if !self.given.contains(&number) {
                        break number;
                    }
                };
                row[identity] = Value::Integer(number);
            }
            Some(identity) if self.waits => {
                if let Value::Integer(number) = row[identity] {
                    self.given.insert(number);
                }
            }
            _ => {}
        }
        for (column, value) in row.iter().enumerate() {
            check_not_null(self.table, column, value)?;
        }
        self.checks.test(row)
    }

    fn insert(&mut self, source: &mut Source, row: &[Value]) -> Result<()> {
        if let Some(identity) = self.table.identity()
            && let Value::Integer(number) = row[identity]
        {
            self.numbers.add(number);
        }
        self.keys.add(self.table, None, None, Some(row))?;
        if let Some(returning) = &mut self.returning {
            returning.add(source, row)?;
        }
        self.rows
            .push(NewRow::new(row.iter().map(NewField::Value))?);
        Ok(())
    }
}

fn insert(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    statement: Insert,
) -> Result<QueryResult> {
    let Insert {
        table,
        columns,
        rows,
        overriding,
        conflict,
        now,
        returning,
    } = statement;
    let table = catalog.table(&table)?;
    let numbers = changes.take_numbers(table);
    let source = &mut Source {
        pager,
        changes,
        catalog,
        is_sample: false,
    };
    let now = now.unwrap_or_else(Timestamp::now);
    let mut inserter = Inserter {
        table,
        numbers,
        checks: Checks::new(table, now, |_| true)?,
        keys: KeyChanges::new(catalog, table),
        returning: Returning::new(source, table, returning)?,
        rows: Vec::new(),
        waits: conflict.is_some(),
        given: HashSet::new(),
    };
    let targets = bind_targets(table, columns)?;
    check_identity(table, &targets, &rows, overriding)?;
    let defaults = defaults_for_rows(table, now, &targets, &rows)?;
    let conflict = conflict.map(|conflict| Conflict::new(source, table, *conflict, now));
    let conflict = conflict.transpose()?;
    let place = table.identity();
    let place = place.and_then(|column| targets.iter().position(|&target| target == column));
    // With `ON CONFLICT`, all of them are needed before the first one is added.
    let mut waiting = Vec::new();
    let mut add = |source: &mut Source, mut row: Vec<Value>, has_number: bool| {
        inserter.complete(source, &mut row, has_number)?;
        match conflict {
            Some(_) => waiting.push(row),
            None => inserter.insert(source, &row)?,
        }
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
    let changed = match conflict {
        Some(conflict) => conflict.resolve(source, &mut inserter, waiting)?,
        None => Vec::new(),
    };
    source.pager.remove_temporary();
    let Inserter {
        numbers,
        mut keys,
        returning,
        rows,
        ..
    } = inserter;
    let count = (rows.len() + changed.len()) as u64;
    replace_rows(pager, changes, catalog, table, changed, numbers)?;
    for row in rows {
        let id = changes.insert(table.id, row);
        keys.references.add_inserted(id);
    }
    actions::finish(pager, changes, catalog, table, keys, now)?;
    let result = QueryResult::Inserted(count);
    Ok(Returning::finish(returning, result))
}

/// What to do with rows whose key is there already.
struct Conflict<'t> {
    table: &'t Table,
    /// For the indexes of the keys that count.
    finders: Vec<KeyFinder<'t>>,
    /// The new values of such a row, and whether it gets them. They can use the
    /// values that are there, and after them those of the row that isn't inserted.
    update: Option<(NewValues, Option<Expr<usize>>)>,
    now: Timestamp,
}

/// The places of columns that get new values.
pub type NewValues = Vec<(usize, Expr<usize>)>;

impl<'t> Conflict<'t> {
    fn new(
        source: &mut Source,
        table: &'t Table,
        conflict: OnConflict,
        now: Timestamp,
    ) -> Result<Conflict<'t>> {
        let mut wanted = conflict.columns.as_ref().map(|names| {
            let places = names.iter().map(|name| table.column_index(name));
            places.collect::<Result<Vec<_>>>()
        });
        if let Some(Ok(wanted)) = &mut wanted {
            wanted.sort_unstable();
        }
        let wanted = wanted.transpose()?;
        let indexes = table.indexes.iter().enumerate();
        let indexes = indexes.filter(|(_, index)| index.unique && index.is_usable());
        let indexes = indexes.filter(|(_, index)| {
            wanted.as_ref().is_none_or(|wanted| {
                let mut columns = index.columns.clone();
                columns.sort_unstable();
                columns == *wanted
            })
        });
        let mut finders: Vec<_> = indexes
            .map(|(number, _)| KeyFinder::new(table, number))
            .collect();
        if let Some(names) = &conflict.columns {
            if finders.is_empty() {
                return Err(Error::Semantic(format!(
                    "ON CONFLICT needs a primary key, UNIQUE or unique index of table '{}' with \
                     exactly these columns: {}",
                    table.name,
                    names.join(", ")
                )));
            }
            finders.truncate(1);
        }
        let update = match conflict.update {
            Some(Assignments { changes, filter }) => {
                let mut scope = Scope::of_table(table);
                scope.add(columns_of(table), "excluded")?;
                let changes = bind_assignments(source, table, &scope, now, changes)?;
                let filter = filter.map(|filter| {
                    let filter = nested::prepare(source, filter, &scope)?;
                    let resolve = |name: &Name| scope.resolve(name);
                    expr::bind_as(filter, DataType::Boolean, "WHERE", &resolve)
                });
                Some((changes, filter.transpose()?))
            }
            None => None,
        };
        Ok(Conflict {
            table,
            finders,
            update,
            now,
        })
    }

    /// Inserts the rows whose keys are new, and returns what the others change.
    fn resolve(
        mut self,
        source: &mut Source,
        inserter: &mut Inserter,
        rows: Vec<Vec<Value>>,
    ) -> Result<Vec<(RowId, NewRow)>> {
        let table = self.table;
        let update = self.update.take();
        let update = update.map(|(values, filter)| {
            let width = table.columns.len();
            let mut used = vec![false; 2 * width];
            for expr in values.iter().map(|(_, value)| value).chain(&filter) {
                expr::add_columns(expr, &mut used);
            }
            used.truncate(width);
            let updater = Updater::new(table, values, self.now, used, &inserter.returning)?;
            Result::Ok((updater, filter))
        });
        let mut update = update.transpose()?;
        if let Some((updater, _)) = &update {
            inserter.keys.references.set_columns(&updater.is_set);
        }
        // The keys of the rows that the statement has added or changed.
        let mut seen: Vec<HashSet<Vec<u8>>> = vec![HashSet::new(); self.finders.len()];
        let (mut changed, mut ids) = (Vec::new(), HashSet::new());
        for row in rows {
            source.pager.interrupter().check()?;
            let keys = self
                .finders
                .iter()
                .map(|finder| finder.index().unique_key(&row));
            let keys: Vec<Option<Vec<u8>>> = keys.collect::<Result<_>>()?;
            let (mut is_seen, mut found) = (false, None);
            for ((finder, seen), key) in self.finders.iter_mut().zip(&seen).zip(&keys) {
                if let Some(key) = key {
                    is_seen = is_seen || seen.contains(key);
                    found = match finder.find(source, key)? {
                        // Otherwise, it has got another key.
                        Some(id) if !ids.contains(&id) => found.or(Some(id)),
                        _ => found,
                    };
                }
            }
            match (&mut update, found) {
                (None, _) if is_seen || found.is_some() => {}
                (Some(_), _) if is_seen => {
                    return Err(Error::Constraint(format!(
                        "ON CONFLICT DO UPDATE would change a row of table '{}' twice, because two \
                         new rows have the same key",
                        table.name
                    )));
                }
                (Some((updater, filter)), Some(id)) => {
                    let Some(new) = updater.update_row(source, inserter, id, &row, filter)? else {
                        continue;
                    };
                    let key = self.finders[0].index().unique_key(&new.0)?;
                    seen[0].extend(key);
                    ids.insert(id);
                    changed.push((id, new.1));
                }
                _ => {
                    for (seen, key) in seen.iter_mut().zip(keys) {
                        seen.extend(key);
                    }
                    inserter.insert(source, &row)?;
                }
            }
        }
        Ok(changed)
    }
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

/// Gives rows of a table new values.
pub struct Updater<'t> {
    table: &'t Table,
    values: NewValues,
    /// Whether each column gets one.
    is_set: Vec<bool>,
    checks: Checks<'t>,
    /// The columns that are needed of what rows were before.
    pub used: Vec<bool>,
}

impl Updater<'_> {
    /// `used` has the columns that the new values need.
    pub fn new<'t>(
        table: &'t Table,
        values: NewValues,
        now: Timestamp,
        mut used: Vec<bool>,
        returning: &Option<Returning>,
    ) -> Result<Updater<'t>> {
        let mut is_set = vec![false; table.columns.len()];
        for (index, _) in &values {
            is_set[*index] = true;
        }
        let checks = Checks::new(table, now, |place| is_set[place])?;
        checks.add_columns(&mut used);
        for (used, needed) in used.iter_mut().zip(used_columns(table, returning)) {
            *used |= needed;
        }
        Ok(Updater {
            table,
            values,
            is_set,
            checks,
            used,
        })
    }

    /// The new version of a row. `row` is what the new values are calculated from,
    /// and begins with the old version.
    pub fn change(
        &self,
        source: &mut Source,
        numbers: &mut Numbers,
        row: &[Value],
    ) -> Result<Vec<Value>> {
        let table = self.table;
        let mut new = row[..table.columns.len()].to_vec();
        for (index, value) in &self.values {
            let value = match value {
                Expr::Default => {
                    Value::Integer(numbers.next(source.pager, source.catalog, table)?)
                }
                value => expr::evaluate(value, row, source)?,
            };
            new[*index] = number::widen(value, table.columns[*index].data_type)?;
            if let Value::Integer(number) = new[*index]
                && table.identity() == Some(*index)
            {
                numbers.add(number);
            }
            check_not_null(table, *index, &new[*index])?;
        }
        self.checks.test(&new)?;
        Ok(new)
    }

    /// The row as it is saved. What stays the same is taken as it is, which leaves
    /// large values where they are.
    pub fn encode(&self, new: &[Value], encoded: &[&[u8]]) -> Result<NewRow> {
        let fields = self.table.columns.iter().enumerate();
        let fields = fields.map(|(place, column)| match encoded.get(place) {
            _ if self.is_set[place] => NewField::Value(&new[place]),
            _ if column.is_dropped() => NewField::Value(&Value::Null),
            Some(field) => NewField::Encoded(field),
            None => NewField::Value(column.added.as_ref().unwrap_or(&Value::Null)),
        });
        NewRow::new(fields)
    }

    /// Changes the row that is in the way of a new one, if it meets the condition.
    /// Returns its new values, and how they are saved.
    fn update_row(
        &self,
        source: &mut Source,
        inserter: &mut Inserter,
        id: RowId,
        excluded: &[Value],
        filter: &Option<Expr<usize>>,
    ) -> Result<Option<(Vec<Value>, NewRow)>> {
        let columns = Columns {
            first: self.used.clone(),
            all: self.used.clone(),
        };
        let mut scan = Scan::of_rows(self.table, columns, vec![id]);
        scan.keep_encoded();
        let Some((_, mut row)) = scan.next(source.pager, source.changes)? else {
            return Ok(None);
        };
        let width = row.len();
        row.extend_from_slice(excluded);
        if let Some(filter) = filter
            && !expr::is_true(filter, &row, source)?
        {
            return Ok(None);
        }
        let new = self.change(source, &mut inserter.numbers, &row)?;
        inserter
            .keys
            .add(self.table, Some(id), Some(&row[..width]), Some(&new))?;
        if let Some(returning) = &mut inserter.returning {
            returning.add(source, &new)?;
        }
        let encoded = self.encode(&new, &scan.encoded()?)?;
        Ok(Some((new, encoded)))
    }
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
    let source = &mut Source {
        pager,
        changes,
        catalog,
        is_sample: false,
    };
    let now = now.unwrap_or_else(Timestamp::now);
    let mut returning = Returning::new(source, table, returning)?;
    let values = bind_assignments(source, table, &Scope::of_table(table), now, assignments)?;
    let mut used = vec![false; table.columns.len()];
    for (_, value) in &values {
        expr::add_columns(value, &mut used);
    }
    let mut keys = KeyChanges::new(catalog, table);
    let updater = Updater::new(table, values, now, used, &returning)?;
    keys.references.set_columns(&updater.is_set);

    // Changed only after the scan, which reads `changes`.
    let mut rows = Vec::new();
    let used = updater.used.clone();
    scan(source, table, filter, used, |source, id, row, encoded| {
        let new = updater.change(source, &mut numbers, row)?;
        keys.add(table, Some(id), Some(row), Some(&new))?;
        if let Some(returning) = &mut returning {
            returning.add(source, &new)?;
        }
        rows.push((id, updater.encode(&new, encoded)?));
        Ok(())
    })?;
    source.pager.remove_temporary();
    let count = rows.len() as u64;
    replace_rows(pager, changes, catalog, table, rows, numbers)?;
    actions::finish(pager, changes, catalog, table, keys, now)?;
    let result = QueryResult::Updated(count);
    Ok(Returning::finish(returning, result))
}

/// Changes rows that a statement has found, and keeps the numbers that it gave them.
pub fn replace_rows(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &Table,
    rows: Vec<(RowId, NewRow)>,
    mut numbers: Numbers,
) -> Result<()> {
    let ids: Vec<_> = rows.iter().map(|(id, _)| *id).collect();
    changes::claim(pager, catalog, table, &ids)?;
    numbers.claim(pager, catalog, table)?;
    changes.put_numbers(table, numbers);
    for (id, row) in rows {
        changes.replace(table.id, id, row)?;
    }
    Ok(())
}

/// Deletes rows that a statement has found.
pub fn remove_rows(
    pager: &mut Pager,
    changes: &mut Changes,
    catalog: &Catalog,
    table: &Table,
    ids: &[RowId],
) -> Result<()> {
    changes::claim(pager, catalog, table, ids)?;
    for &id in ids {
        changes.remove(table.id, id)?;
    }
    Ok(())
}

/// The place in the table of each column that an UPDATE sets, and its new value.
/// That is only `DEFAULT` for a number that each row gets automatically.
fn bind_assignments(
    source: &mut Source,
    table: &Table,
    scope: &Scope,
    now: Timestamp,
    assignments: Vec<(String, Expr)>,
) -> Result<NewValues> {
    let defaults = defaults(table, now, |place| {
        let mut changes = assignments.iter();
        let column = &table.columns[place].name;
        changes.any(|(name, value)| *value == Expr::Default && name == column)
    })?;
    let mut bound = NewValues::with_capacity(assignments.len());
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
        let value = nested::prepare(source, value, scope)?;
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
    let (mut ids, mut keys) = (Vec::new(), KeyChanges::new(catalog, table));
    let used = used_columns(table, &returning);
    scan(source, table, filter, used, |source, id, row, _| {
        ids.push(id);
        if let Some(returning) = &mut returning {
            returning.add(source, row)?;
        }
        keys.add(table, Some(id), Some(row), None)
    })?;
    source.pager.remove_temporary();
    remove_rows(pager, changes, catalog, table, &ids)?;
    actions::finish(pager, changes, catalog, table, keys, Timestamp::now())?;
    let result = QueryResult::Deleted(ids.len() as u64);
    Ok(Returning::finish(returning, result))
}

/// The columns of changed rows that are needed for the keys, and for what the
/// statement gives back.
pub fn used_columns(table: &Table, returning: &Option<Returning>) -> Vec<bool> {
    let usable = table.indexes.iter().filter(|index| index.is_usable());
    let foreign_keys = table.foreign_keys.iter().map(|key| &key.columns[..]);
    let used = usable.map(|index| &index.columns[..]).chain(foreign_keys);
    let mut used = table.columns_in(used);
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
