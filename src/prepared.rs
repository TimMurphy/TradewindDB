//! Statements that are parsed once, and the values of their parameters.

use crate::error::{Error, Result};
use crate::sql;
use crate::sql::ast::{Command, Expr, Item, JoinCondition, Select, Statement};
use crate::value::Value;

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
    let Command::Statement(statement) = command else {
        return false;
    };
    match statement {
        Statement::Select(_) | Statement::Explain(_) => true,
        Statement::Insert { returning, .. }
        | Statement::Update { returning, .. }
        | Statement::Delete { returning, .. } => !returning.is_empty(),
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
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
        check_count(self.parameters, values)?;
        insert_values(self.command.clone(), self.parameters, values)
    }
}

fn check_count(parameters: usize, values: &[Value]) -> Result<()> {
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
    check_count(parameters, values)?;
    match command {
        Command::Statement(statement) if parameters > 0 => {
            map_statement(statement, &|expr| insert_into(expr, values)).map(Command::Statement)
        }
        command => Ok(command),
    }
}

fn insert_into(expr: Expr, values: &[Value]) -> Result<Expr> {
    match expr {
        Expr::Parameter(index) => Ok(Expr::Literal(values[index].clone())),
        expr => expr.map_children(&mut Ok, &mut |operand| insert_into(operand, values)),
    }
}

/// Replaces each expression of a statement.
fn map_statement(statement: Statement, map: &dyn Fn(Expr) -> Result<Expr>) -> Result<Statement> {
    Ok(match statement {
        Statement::CreateTable { .. }
        | Statement::CreateIndex { .. }
        | Statement::DropIndex { .. } => statement,
        Statement::Insert {
            table,
            columns,
            rows,
            returning,
        } => {
            let rows = rows.into_iter().map(|row| map_all(row, map));
            Statement::Insert {
                table,
                columns,
                rows: rows.collect::<Result<_>>()?,
                returning: map_items(returning, map)?,
            }
        }
        Statement::Select(select) => Statement::Select(Box::new(map_select(*select, map)?)),
        Statement::Update {
            table,
            changes,
            filter,
            returning,
        } => {
            let changes = changes.into_iter();
            let changes = changes.map(|(column, value)| Ok((column, map(value)?)));
            Statement::Update {
                table,
                changes: changes.collect::<Result<_>>()?,
                filter: filter.map(map).transpose()?,
                returning: map_items(returning, map)?,
            }
        }
        Statement::Delete {
            table,
            filter,
            returning,
        } => Statement::Delete {
            table,
            filter: filter.map(map).transpose()?,
            returning: map_items(returning, map)?,
        },
        Statement::Explain(statement) => {
            Statement::Explain(Box::new(map_statement(*statement, map)?))
        }
    })
}

fn map_select(mut select: Select, map: &dyn Fn(Expr) -> Result<Expr>) -> Result<Select> {
    select.items = map_items(select.items, map)?;
    for joined in &mut select.tables {
        let condition = std::mem::replace(&mut joined.condition, JoinCondition::None);
        joined.condition = match condition {
            JoinCondition::On(condition) => JoinCondition::On(map(condition)?),
            other => other,
        };
    }
    let order = select.order.into_iter().map(|mut order| {
        order.expr = map(order.expr)?;
        Ok(order)
    });
    select.order = order.collect::<Result<_>>()?;
    select.group = map_all(select.group, map)?;
    select.filter = select.filter.map(map).transpose()?;
    select.group_filter = select.group_filter.map(map).transpose()?;
    select.limit = select.limit.map(map).transpose()?;
    select.offset = select.offset.map(map).transpose()?;
    Ok(select)
}

fn map_items(items: Vec<Item>, map: &dyn Fn(Expr) -> Result<Expr>) -> Result<Vec<Item>> {
    let items = items.into_iter().map(|item| match item {
        Item::All(table) => Ok(Item::All(table)),
        Item::Expr(expr, name) => Ok(Item::Expr(map(expr)?, name)),
    });
    items.collect()
}

fn map_all(exprs: Vec<Expr>, map: &dyn Fn(Expr) -> Result<Expr>) -> Result<Vec<Expr>> {
    exprs.into_iter().map(map).collect()
}
