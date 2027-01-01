//! Statements that are parsed once, and the values of their parameters.

use std::sync::Arc;

use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::expr::ExprType;
use crate::nested::Nested;
use crate::sql;
use crate::sql::ast::{
    Assignments, Cast, Command, Expr, From, Insert, JoinCondition, Joined, NewRows, OnConflict,
    Select, Statement, Subquery, map_items, map_list,
};
use crate::sql::{MAX_DEPTH, MAX_QUERIES, MAX_TABLES, QUERY_DEPTH, TOO_DEEP};
use crate::time::Timestamp;
use crate::value::{DataType, Exact, Value};
use crate::views::View;

/// An SQL statement that has been parsed, to be run any number of times with
/// [`Database::execute_with`](crate::Database::execute_with).
///
/// It doesn't belong to a database, so it can be used with several, and from
/// several threads. The tables that it names are looked up each time it runs, so
/// it also fits if they have changed since. That is when the best way to run it
/// is chosen too, for the values that it gets then.
///
/// ```
/// use tradewinddb::{Database, Prepared, Value};
///
/// # let path = std::env::temp_dir().join(format!("tradewind-doc-prepared-{}.tradewind", std::process::id()));
/// # let _ = std::fs::remove_file(&path);
/// let mut db = Database::open(&path)?;
/// db.execute("CREATE TABLE ports (name TEXT NOT NULL, depth INTEGER)")?;
/// let insert = Prepared::new("INSERT INTO ports VALUES (?, ?)")?;
/// for (name, depth) in [("Lisbon", 17), ("Macau", 4)] {
///     db.execute_with(&insert, &[Value::Text(name.into()), Value::Integer(depth)])?;
/// }
/// # drop(db);
/// # std::fs::remove_file(&path)?;
/// # Ok::<(), tradewinddb::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Prepared {
    command: Command,
    parameters: usize,
}

impl Prepared {
    /// Parses one SQL statement, which may end with a semicolon. Whether its
    /// tables and columns exist is only checked when it runs.
    pub fn new(sql: &str) -> Result<Prepared> {
        let (command, parameters) = sql::parse(sql)?;
        Ok(Prepared {
            command,
            parameters,
        })
    }

    /// How many values the statement needs: one for each `?`, or as many as the
    /// highest number, such as 3 for `?3`.
    pub fn parameters(&self) -> usize {
        self.parameters
    }

    /// Whether the statement gives back rows, even if it finds none: `SELECT`,
    /// `EXPLAIN`, and anything with `RETURNING`. These are what
    /// [`Database::query`](crate::Database::query) can run.
    pub fn has_rows(&self) -> bool {
        has_rows(&self.command)
    }
}

pub(crate) fn has_rows(command: &Command) -> bool {
    let (Command::Statement(statement) | Command::Timed(statement)) = command else {
        return false;
    };
    match statement {
        Statement::Select(_) | Statement::Explain(_) => true,
        Statement::Insert(Insert { returning, .. })
        | Statement::Update { returning, .. }
        | Statement::Delete { returning, .. } => !returning.is_empty(),
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::AlterTable { .. }
        | Statement::AlterIndex { .. }
        | Statement::DropTable { .. }
        | Statement::DropIndex { .. }
        | Statement::Reindex { .. }
        | Statement::Rebuild(_)
        | Statement::CreateView { .. }
        | Statement::DropView { .. } => false,
    }
}

/// What [`Database::execute_with`](crate::Database::execute_with) can run: SQL
/// text, or a [`Prepared`] statement.
pub trait Sql: private::Sql {}

impl Sql for &str {}
impl Sql for &String {}
impl Sql for &Prepared {}

pub(crate) mod private {
    use super::{Command, Result, Value};

    pub trait Sql {
        /// Makes what is to be run, with values in place of the parameters.
        fn command(&self, values: &[Value]) -> Result<Command>;
    }
}

impl private::Sql for &str {
    fn command(&self, values: &[Value]) -> Result<Command> {
        let (command, parameters) = sql::parse(self)?;
        insert_values(command, parameters, values)
    }
}

impl private::Sql for &String {
    fn command(&self, values: &[Value]) -> Result<Command> {
        self.as_str().command(values)
    }
}

impl private::Sql for &Prepared {
    fn command(&self, values: &[Value]) -> Result<Command> {
        check_values(self.parameters, values)?;
        // Also without parameters, because subqueries keep what they have found,
        // which is only right for one run.
        match self.command.clone() {
            Command::Statement(statement) | Command::Timed(statement) => {
                insert_into_statement(statement, values).map(Command::Statement)
            }
            command => Ok(command),
        }
    }
}

fn check_values(parameters: usize, values: &[Value]) -> Result<()> {
    let is_finite = |value: &Value| !matches!(value, Value::Real(real) if !real.is_finite());
    if let Some(value) = values.iter().find(|value| !is_finite(value)) {
        return Err(Error::Type(format!("{value} can't be used as a value")));
    }
    if parameters == values.len() {
        return Ok(());
    }
    let plural = if parameters == 1 { "" } else { "s" };
    Err(Error::Semantic(format!(
        "the statement has {parameters} parameter{plural}, but the number of values given is {}",
        values.len()
    )))
}

/// Puts the values in the place of the parameters. They become literals of the
/// syntax tree and are never part of any text, so nothing in them can be taken
/// for SQL.
fn insert_values(command: Command, parameters: usize, values: &[Value]) -> Result<Command> {
    check_values(parameters, values)?;
    match command {
        Command::Statement(statement) if parameters > 0 => {
            insert_into_statement(statement, values).map(Command::Statement)
        }
        command => insert_time(command, values),
    }
}

/// Puts the current time where the command uses it, and the values where it has
/// parameters. To be called right before it runs.
pub(crate) fn insert_time(command: Command, values: &[Value]) -> Result<Command> {
    match command {
        Command::Timed(statement) => {
            insert_into_statement(statement, values).map(Command::Statement)
        }
        command => Ok(command),
    }
}

/// Does that in a query, and in those inside of it. The ones that have no
/// parameters stay what they are, with all that they have found. `types` are those
/// of the parameters, which a `NULL` doesn't tell.
pub(crate) fn insert_into_query(
    select: Select,
    values: &[Value],
    types: &[ExprType],
) -> Result<Select> {
    Inserter {
        values,
        types,
        keep: true,
        ..Inserter::new(Timestamp::EPOCH)
    }
    .query(select)
}

/// Puts this time where the value for a column uses the current one.
pub(crate) fn insert_now(expr: Expr, now: Timestamp) -> Result<Expr> {
    Inserter {
        keep: true,
        ..Inserter::new(now)
    }
    .expr(expr)
}

/// Puts the queries of views in the place of their names. To be called for every run of
/// a statement, right before it.
pub(crate) fn insert_views(statement: Statement, catalog: &Catalog) -> Result<Statement> {
    if !catalog.has_views() {
        return Ok(statement);
    }
    insert_all(
        statement,
        Inserter {
            catalog: Some(catalog),
            ..Inserter::new(Timestamp::now())
        },
    )
}

/// The query of a view that isn't in the catalog yet. This fails if it goes beyond a
/// limit as soon as another query reads it.
pub(crate) fn query_of_view(view: &View, catalog: &Catalog) -> Result<Select> {
    Inserter {
        catalog: Some(catalog),
        // The view itself.
        tables: 1,
        ..Inserter::new(Timestamp::now())
    }
    .view(view)
}

struct Inserter<'v> {
    values: &'v [Value],
    /// Empty if they aren't known.
    types: &'v [ExprType],
    /// The same for the whole statement.
    now: Timestamp,
    /// How many parameters have been replaced.
    count: usize,
    /// Whether subqueries without parameters stay the same, rather than start again.
    keep: bool,
    /// Where to look for views, if they are to be replaced.
    catalog: Option<&'v Catalog>,
    /// How deep in expressions and queries this is, as the parser counts it.
    depth: usize,
    /// How many queries were added by views.
    queries: usize,
    /// How many tables there are so far in the queries that this is in.
    tables: usize,
}

fn map_changes(
    changes: Vec<(String, Expr)>,
    map: &mut dyn FnMut(Expr) -> Result<Expr>,
) -> Result<Vec<(String, Expr)>> {
    let changes = changes.into_iter();
    changes
        .map(|(column, value)| Ok((column, map(value)?)))
        .collect()
}

impl<'v> Inserter<'v> {
    fn new(now: Timestamp) -> Inserter<'v> {
        Inserter {
            values: &[],
            types: &[],
            now,
            count: 0,
            keep: false,
            catalog: None,
            depth: 0,
            queries: 0,
            tables: 0,
        }
    }

    fn conflict(&mut self, conflict: OnConflict) -> Result<OnConflict> {
        let update = conflict.update.map(|Assignments { changes, filter }| {
            Result::Ok(Assignments {
                changes: map_changes(changes, &mut |expr| self.expr(expr))?,
                filter: filter.map(|filter| self.expr(filter)).transpose()?,
            })
        });
        Ok(OnConflict {
            update: update.transpose()?,
            ..conflict
        })
    }

    fn query(&mut self, select: Select) -> Result<Select> {
        // The parser doesn't add the tables of `FROM` to those in these either.
        let items = map_items(select.items, &mut |expr| self.expr(expr))?;
        let order = select.order.into_iter().map(|mut order| {
            order.expr = self.expr(order.expr)?;
            Ok(order)
        });
        let order = order.collect::<Result<_>>()?;
        let limit = select.limit.map(|limit| self.expr(limit)).transpose()?;
        let offset = select.offset.map(|offset| self.expr(offset)).transpose()?;
        let mut tables = select.tables;
        for joined in &mut tables {
            self.table(joined)?;
            if let JoinCondition::On(condition) = &mut joined.condition {
                let expr = std::mem::replace(condition, Expr::Literal(Exact(Value::Null)));
                *condition = self.expr(expr)?;
            }
        }
        let mut map = |expr| self.expr(expr);
        Ok(Select {
            distinct: select.distinct,
            items,
            tables,
            filter: select.filter.map(&mut map).transpose()?,
            group: map_list(select.group, &mut map)?,
            group_filter: select.group_filter.map(&mut map).transpose()?,
            order,
            limit,
            offset,
        })
    }

    fn nested_query(&mut self, select: Select) -> Result<Select> {
        self.depth += QUERY_DEPTH;
        let select = self.query(select)?;
        self.depth -= QUERY_DEPTH;
        Ok(select)
    }

    fn table(&mut self, joined: &mut Joined) -> Result<()> {
        let table = std::mem::replace(&mut joined.table, From::Table(String::new()));
        let before = self.tables;
        joined.table = match table {
            From::Table(name) => match self.catalog.and_then(|catalog| catalog.view(&name)) {
                Some(view) => {
                    self.now = joined.now.unwrap_or(self.now);
                    joined.is_named = true;
                    From::Query(Box::new(self.view(view)?))
                }
                None => {
                    if !self.keep && self.catalog.is_none() {
                        joined.now = Some(self.now);
                    }
                    From::Table(name)
                }
            },
            From::Listed(listed) => From::Listed(listed),
            From::Query(query) => From::Query(Box::new(self.nested_query(*query)?)),
            From::Combined(operator, queries) => {
                let mut most = before;
                let queries = queries.into_iter().map(|query| {
                    self.tables = before;
                    let query = self.nested_query(query);
                    most = most.max(self.tables);
                    query
                });
                let queries = queries.collect::<Result<_>>()?;
                // What combines them isn't a join.
                self.tables = most;
                joined.table = From::Combined(operator, queries);
                return Ok(());
            }
        };
        if !joined.table.is_single() {
            self.tables += 1;
        }
        // Without views, the parser has counted them.
        if self.queries > 0 && self.tables > MAX_TABLES {
            return Err(Error::Limit(format!(
                "with its views, a query can join up to {MAX_TABLES} tables"
            )));
        }
        Ok(())
    }

    /// The query of a view.
    fn view(&mut self, view: &View) -> Result<Select> {
        if self.depth + QUERY_DEPTH + view.size.depth > MAX_DEPTH {
            return Err(Error::Limit(format!(
                "with view '{}', {TOO_DEEP}",
                view.name
            )));
        }
        self.queries += view.size.queries;
        if self.queries > MAX_QUERIES {
            return Err(Error::Limit(format!(
                "with the queries of views in their places, there are more than {MAX_QUERIES}"
            )));
        }
        self.nested_query(view.select.clone())
    }

    fn expr(&mut self, expr: Expr) -> Result<Expr> {
        match expr {
            Expr::Parameter(index) => {
                self.count += 1;
                Ok(match (&self.values[index], self.types.get(index)) {
                    (Value::Null, Some(Some(data_type))) => Expr::Cast(Box::new(Cast {
                        operand: Expr::Literal(Exact(Value::Null)),
                        data_type: *data_type,
                        is_explicit: true,
                    })),
                    // There is only one zero.
                    (Value::Real(real), _) => Expr::Literal(Exact(Value::Real(real + 0.0))),
                    (value, _) => Expr::Literal(Exact(value.clone())),
                })
            }
            Expr::Now(data_type) => Ok(Expr::Literal(Exact(match data_type {
                DataType::Date => Value::Date(self.now.date()),
                _ => Value::Timestamp(self.now),
            }))),
            Expr::Subquery(subquery) => self.subquery(subquery),
            expr => {
                self.depth += 1;
                let expr = expr.map_children(&mut Ok, &mut |operand| self.expr(operand));
                self.depth -= 1;
                expr
            }
        }
    }

    fn subquery(&mut self, mut subquery: Box<Subquery>) -> Result<Expr> {
        let before = self.count;
        let tables = self.tables;
        let select = self.nested_query(subquery.query.select.clone())?;
        self.tables = tables;
        if !self.keep || self.count > before {
            subquery.query = Arc::new(Nested::new(select));
        }
        subquery.operand = match subquery.operand {
            Some(operand) => Some(self.expr(operand)?),
            None => None,
        };
        Ok(Expr::Subquery(subquery))
    }
}

fn insert_into_statement(statement: Statement, values: &[Value]) -> Result<Statement> {
    let now = Timestamp::now();
    insert_all(
        statement,
        Inserter {
            values,
            ..Inserter::new(now)
        },
    )
}

fn insert_all(statement: Statement, mut inserter: Inserter) -> Result<Statement> {
    if let Statement::Insert(Insert { now: Some(now), .. })
    | Statement::Update { now: Some(now), .. } = &statement
    {
        inserter.now = *now;
    }
    if let Statement::Select(select) = statement {
        return Ok(Statement::Select(Box::new(inserter.query(*select)?)));
    }
    let now = Some(inserter.now);
    let mut map = |expr| inserter.expr(expr);
    Ok(match statement {
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::AlterTable { .. }
        | Statement::AlterIndex { .. }
        | Statement::DropTable { .. }
        | Statement::DropIndex { .. }
        | Statement::Reindex { .. }
        | Statement::Rebuild(_)
        | Statement::CreateView { .. }
        | Statement::DropView { .. } => statement,
        Statement::Insert(statement) => {
            let Insert {
                rows,
                conflict,
                returning,
                ..
            } = statement;
            Statement::Insert(Insert {
                now,
                rows: match rows {
                    NewRows::Values(rows) => {
                        let rows = rows.into_iter().map(|row| map_list(row, &mut map));
                        NewRows::Values(rows.collect::<Result<_>>()?)
                    }
                    NewRows::Query(query) => {
                        let query = inserter.query(*query)?;
                        inserter.tables = 0;
                        NewRows::Query(Box::new(query))
                    }
                },
                conflict: match conflict {
                    Some(conflict) => Some(Box::new(inserter.conflict(*conflict)?)),
                    None => None,
                },
                returning: map_items(returning, &mut |expr| inserter.expr(expr))?,
                ..statement
            })
        }
        Statement::Select(_) => unreachable!("this is above"),
        Statement::Update {
            table,
            changes,
            filter,
            returning,
            ..
        } => Statement::Update {
            table,
            now,
            changes: map_changes(changes, &mut map)?,
            filter: filter.map(&mut map).transpose()?,
            returning: map_items(returning, &mut map)?,
        },
        Statement::Delete {
            table,
            filter,
            returning,
        } => Statement::Delete {
            table,
            filter: filter.map(&mut map).transpose()?,
            returning: map_items(returning, &mut map)?,
        },
        Statement::Explain(statement) => {
            Statement::Explain(Box::new(insert_all(*statement, inserter)?))
        }
    })
}
