//! Statements that are parsed once, and the values of their parameters.

use std::sync::Arc;

use crate::error::{Error, Result};
use crate::expr::ExprType;
use crate::nested::Nested;
use crate::sql;
use crate::sql::ast::{
    Assignments, Cast, Command, Expr, Insert, NewRows, OnConflict, Select, Statement, Subquery,
    map_items, map_list,
};
use crate::time::Timestamp;
use crate::value::{DataType, Exact, Value};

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
        | Statement::DropIndex { .. } => false,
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
        now: Timestamp::EPOCH,
        count: 0,
        keep: true,
    }
    .query(select)
}

/// Puts this time where the value for a column uses the current one.
pub(crate) fn insert_now(expr: Expr, now: Timestamp) -> Result<Expr> {
    Inserter {
        values: &[],
        types: &[],
        now,
        count: 0,
        keep: true,
    }
    .expr(expr)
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

impl Inserter<'_> {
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
        let select = select.map_queries(&mut |query, _| self.query(query))?;
        select.map(&mut |expr| self.expr(expr))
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
            expr => expr.map_children(&mut Ok, &mut |operand| self.expr(operand)),
        }
    }

    fn subquery(&mut self, mut subquery: Box<Subquery>) -> Result<Expr> {
        let before = self.count;
        let select = self.query(subquery.query.select.clone())?;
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
    let mut inserter = Inserter {
        values,
        types: &[],
        now: Timestamp::now(),
        count: 0,
        keep: false,
    };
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
        | Statement::DropIndex { .. } => statement,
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
                    NewRows::Query(query) => NewRows::Query(Box::new(inserter.query(*query)?)),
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
            Statement::Explain(Box::new(insert_into_statement(*statement, values)?))
        }
    })
}
