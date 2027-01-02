use std::fmt;
use std::sync::Arc;

use crate::error::Result;
use crate::nested::Nested;
use crate::time::{Field, Timestamp};
use crate::value::{DataType, Exact, Value};
use crate::views::Listed;

/// Anything that can be executed.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Begin,
    Commit,
    Rollback,
    Statement(Statement),
    /// One with [`Expr::Now`].
    Timed(Statement),
}

/// A command that reads or changes tables. `returning` is what it gives back of
/// the rows that it changes, and empty without that clause.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<Column>,
        rules: Rules,
        /// Whether to do nothing if there is one.
        if_missing: bool,
    },
    DropTable {
        name: String,
        /// Whether to do nothing if there is none.
        if_exists: bool,
    },
    AlterTable {
        name: String,
        change: Alteration,
    },
    /// Renames an index.
    AlterIndex {
        name: String,
        new_name: String,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
        if_missing: bool,
    },
    DropIndex {
        name: String,
        if_exists: bool,
    },
    /// Builds an index again, or all those of a table.
    Reindex {
        name: String,
        /// Whether that is a table.
        is_table: bool,
    },
    /// Builds the index with this number again, which is a part of the above.
    Rebuild(u32),
    CreateView {
        name: String,
        /// Its query.
        sql: String,
        if_missing: bool,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    Insert(Insert),
    Select(Box<Select>),
    Update {
        table: String,
        /// Columns and their new values.
        changes: Vec<(String, Expr)>,
        now: Option<Timestamp>,
        filter: Option<Expr>,
        returning: Vec<Item>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
        returning: Vec<Item>,
    },
    /// Is only a query or a change of rows.
    Explain(Box<Statement>),
}

impl Statement {
    /// Whether it changes nothing.
    pub fn is_query(&self) -> bool {
        matches!(self, Statement::Select(_) | Statement::Explain(_))
    }

    /// Whether it changes rows of a table and nothing else, and has no query in it.
    /// Then how long it takes depends only on the pages that it reads.
    pub fn changes_rows_without_query(&self) -> bool {
        let plain = |expr: &Expr| !crate::nested::has_subquery(expr);
        let items = |items: &[Item]| {
            items.iter().all(|item| match item {
                Item::All(_) => true,
                Item::Expr(expr, _) => plain(expr),
            })
        };
        let assignments = |changes: &[(String, Expr)], filter: &Option<Expr>| {
            changes.iter().all(|(_, expr)| plain(expr)) && filter.iter().all(plain)
        };
        match self {
            Statement::Insert(insert) => {
                let NewRows::Values(rows) = &insert.rows else {
                    return false;
                };
                let update = insert.conflict.as_ref().and_then(|c| c.update.as_ref());
                rows.iter().flatten().all(plain)
                    && update.is_none_or(|update| assignments(&update.changes, &update.filter))
                    && items(&insert.returning)
            }
            Statement::Update {
                changes,
                filter,
                returning,
                ..
            } => assignments(changes, filter) && items(returning),
            Statement::Delete {
                filter, returning, ..
            } => filter.iter().all(plain) && items(returning),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    pub table: String,
    /// `None` if the statement has no column list.
    pub columns: Option<Vec<String>>,
    pub rows: NewRows,
    /// Whether they can have numbers that are otherwise always assigned
    /// automatically.
    pub overriding: bool,
    pub conflict: Option<Box<OnConflict>>,
    /// The time of the statement, if it is known already, for defaults.
    pub now: Option<Timestamp>,
    pub returning: Vec<Item>,
}

/// What an `INSERT` does with a row whose key is there already.
#[derive(Debug, Clone, PartialEq)]
pub struct OnConflict {
    /// The columns of the key. Without them, it is any.
    pub columns: Option<Vec<String>>,
    /// Nothing if this is `None`.
    pub update: Option<Assignments>,
}

/// How to change the row that is there already.
#[derive(Debug, Clone, PartialEq)]
pub struct Assignments {
    /// Columns and their new values.
    pub changes: Vec<(String, Expr)>,
    /// Without it, every such row is changed.
    pub filter: Option<Expr>,
}

/// Where an `INSERT` gets its rows from.
#[derive(Debug, Clone, PartialEq)]
pub enum NewRows {
    Values(Vec<Vec<Expr>>),
    Query(Box<Select>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<Item>,
    /// Without a table, the result is calculated once.
    pub tables: Vec<Joined>,
    pub filter: Option<Expr>,
    pub group: Vec<Expr>,
    /// The `HAVING` clause.
    pub group_filter: Option<Expr>,
    pub order: Vec<OrderBy>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

impl Select {
    /// Combines the rows of queries.
    pub fn combine(operator: SetOperator, mut first: Select, second: Select) -> Select {
        let is_plain = first.order.is_empty() && first.limit.is_none() && first.offset.is_none();
        if is_plain
            && let Some(From::Combined(other, queries)) =
                first.tables.first_mut().map(|t| &mut t.table)
            && *other == operator
        {
            queries.push(second);
            return first;
        }
        Select::around(From::Combined(operator, vec![first, second]))
    }

    /// Whether this only picks columns of one table. That is how the SQL of a view says
    /// what the table was like, so it doesn't count towards any limit in `FROM`.
    pub fn is_projection(&self) -> bool {
        let is_plain = |item: &Item| match item {
            Item::All(_) => true,
            Item::Expr(expr, _) => matches!(expr, Expr::Column(_) | Expr::Literal(_)),
        };
        matches!(
            self.tables[..],
            [Joined {
                table: From::Table(_) | From::Listed(_),
                ..
            }]
        ) && self.items.iter().all(is_plain)
            && !self.distinct
            && self.filter.is_none()
            && self.group.is_empty()
            && self.group_filter.is_none()
            && self.order.is_empty()
            && self.limit.is_none()
            && self.offset.is_none()
    }

    /// Takes all rows of something.
    pub fn around(table: From) -> Select {
        Select {
            distinct: false,
            items: vec![Item::All(None)],
            tables: vec![Joined {
                table,
                name: String::new(),
                columns: Vec::new(),
                is_named: false,
                now: None,
                keep: false,
                condition: JoinCondition::None,
            }],
            filter: None,
            group: Vec::new(),
            group_filter: None,
            order: Vec::new(),
            limit: None,
            offset: None,
        }
    }

    /// Calls `visit` with each expression, but not those of the queries in `FROM`.
    pub fn for_each_expr<'s>(&'s self, visit: &mut dyn FnMut(&'s Expr)) {
        for item in &self.items {
            if let Item::Expr(expr, _) = item {
                visit(expr);
            }
        }
        for joined in &self.tables {
            if let JoinCondition::On(condition) = &joined.condition {
                visit(condition);
            }
        }
        let order = self.order.iter().map(|order| &order.expr);
        let others = [&self.filter, &self.group_filter, &self.limit, &self.offset];
        let others = others.into_iter().flatten();
        order.chain(&self.group).chain(others).for_each(visit);
    }

    /// Calls `visit` with each query in `FROM`.
    pub fn for_each_query<'s>(&'s self, visit: &mut dyn FnMut(&'s Select)) {
        for joined in &self.tables {
            match &joined.table {
                From::Table(_) | From::Listed(_) => {}
                From::Query(query) => visit(query),
                From::Combined(_, queries) => queries.iter().for_each(&mut *visit),
            }
        }
    }

    /// Replaces each expression, but not those of the queries in `FROM`.
    pub fn map(mut self, map: &mut dyn FnMut(Expr) -> Result<Expr>) -> Result<Select> {
        self.items = map_items(self.items, map)?;
        for joined in &mut self.tables {
            let condition = std::mem::replace(&mut joined.condition, JoinCondition::None);
            joined.condition = match condition {
                JoinCondition::On(condition) => JoinCondition::On(map(condition)?),
                other => other,
            };
        }
        let order = self.order.into_iter().map(|mut order| {
            order.expr = map(order.expr)?;
            Ok(order)
        });
        self.order = order.collect::<Result<_>>()?;
        self.group = map_list(self.group, map)?;
        self.filter = self.filter.map(&mut *map).transpose()?;
        self.group_filter = self.group_filter.map(&mut *map).transpose()?;
        self.limit = self.limit.map(&mut *map).transpose()?;
        self.offset = self.offset.map(map).transpose()?;
        Ok(self)
    }

    /// Replaces each query in `FROM`. `map` also gets whether it is one from `WITH`.
    pub fn map_queries(
        mut self,
        map: &mut dyn FnMut(Select, bool) -> Result<Select>,
    ) -> Result<Select> {
        for joined in &mut self.tables {
            let table = std::mem::replace(&mut joined.table, From::Table(String::new()));
            joined.table = match table {
                From::Query(query) => From::Query(Box::new(map(*query, joined.is_named)?)),
                From::Combined(operator, queries) => {
                    let queries = queries.into_iter().map(|query| map(query, false));
                    From::Combined(operator, queries.collect::<Result<_>>()?)
                }
                table => table,
            };
        }
        Ok(self)
    }
}

pub fn map_items(items: Vec<Item>, map: &mut dyn FnMut(Expr) -> Result<Expr>) -> Result<Vec<Item>> {
    let items = items.into_iter().map(|item| match item {
        Item::All(table) => Ok(Item::All(table)),
        Item::Expr(expr, name) => Ok(Item::Expr(map(expr)?, name)),
    });
    items.collect()
}

/// A table in `FROM`, and how it is joined with the ones before it.
#[derive(Debug, Clone, PartialEq)]
pub struct Joined {
    pub table: From,
    /// What the statement calls it.
    pub name: String,
    /// Other names for its first columns.
    pub columns: Vec<String>,
    /// Whether this is a query that `WITH` has given a name to, or a view. It can't use
    /// columns of the queries around it, because these can be different ones in
    /// each place where it is used.
    pub is_named: bool,
    /// The time of the statement, if it is known already, for a view.
    pub now: Option<Timestamp>,
    /// Whether rows stay that have no partner in this table.
    pub keep: bool,
    /// The first table has none.
    pub condition: JoinCondition,
}

/// What a query reads from.
#[derive(Debug, Clone, PartialEq)]
pub enum From {
    /// A table, or a view that hasn't been replaced by its query yet.
    Table(String),
    /// A table in a view.
    Listed(Arc<Listed>),
    Query(Box<Select>),
    /// Several queries whose rows are combined. They have no name.
    Combined(SetOperator, Vec<Select>),
}

impl From {
    /// Whether this is a query that reads a single table, which takes its place. There
    /// is nothing to join in it.
    pub fn is_single(&self) -> bool {
        let From::Query(query) = self else {
            return false;
        };
        let tables = query.tables.iter().map(|joined| &joined.table);
        matches!(
            tables.collect::<Vec<_>>()[..],
            [From::Table(_) | From::Listed(_)]
        )
    }
}

/// What to do with the rows of queries, from left to right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetOperator {
    /// Takes all of them.
    UnionAll,
    /// Takes each only once.
    Union,
    /// Takes those that all queries have.
    Intersect,
    /// Takes those of the first query that no other one has.
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JoinCondition {
    None,
    On(Expr),
    Using(Vec<String>),
}

/// One of the things that a result is sorted by.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderBy {
    pub expr: Expr,
    pub descending: bool,
}

/// What a `SELECT` or `RETURNING` lists.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// `*`, or `t.*`
    All(Option<String>),
    /// An expression, and what the column of the result is called.
    Expr(Expr, String),
}

/// A column definition.
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    pub data_type: DataType,
    pub not_null: bool,
    pub default: Option<ColumnDefault>,
    pub identity: Option<Identity>,
    /// What it has in rows that are shorter, because they are from before it was
    /// added. `None` if there can't be any.
    pub added: Option<Value>,
}

impl Column {
    /// Whether it has been dropped. Its place stays, because rows aren't
    /// rewritten, but it has no name any more.
    pub fn is_dropped(&self) -> bool {
        self.name.is_empty()
    }
}

/// What `ALTER TABLE` changes.
#[derive(Debug, Clone, PartialEq)]
pub enum Alteration {
    Rename(String),
    RenameColumn(String, String),
    /// With the key that it is, if any.
    AddColumn(Column, Rules),
    DropColumn(String),
    /// With a single one.
    AddRule(Rules),
    /// A `CHECK` or foreign key, by its name.
    DropRule(String),
}

/// Whether a column whose numbers are assigned automatically can also be given one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Identity {
    Always,
    ByDefault,
}

/// What a column has in rows that are inserted without it.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDefault {
    pub expr: Expr,
    /// The same as it was written.
    pub sql: String,
}

/// What the definition of a table or a column asks of the rows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rules {
    pub keys: Vec<UniqueKey>,
    pub checks: Vec<NewCheck>,
    pub foreign_keys: Vec<NewForeignKey>,
    /// The one before the first number that is assigned automatically, if the statement says
    /// which that is.
    pub last_number: Option<i64>,
}

/// A foreign key in a statement.
#[derive(Debug, Clone, PartialEq)]
pub struct NewForeignKey {
    pub name: Option<String>,
    pub columns: Vec<String>,
    /// The table that it refers to.
    pub table: String,
    /// The columns of that, or `None` for its primary key.
    pub others: Option<Vec<String>>,
    pub on_delete: Action,
    pub on_update: Action,
}

/// What happens to rows that refer to one that is deleted, or whose key is changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Action {
    /// The statement fails, unless nothing refers to the key at its end, or another
    /// row has it.
    #[default]
    None,
    /// The same, but it doesn't matter whether another row has the key.
    Restrict,
    /// They are deleted too, or refer to the new key.
    Cascade,
    SetNull,
    SetDefault,
}

impl Action {
    /// In the order of their numbers in the file.
    pub const ALL: [(Action, &str); 5] = [
        (Action::None, "NO ACTION"),
        (Action::Restrict, "RESTRICT"),
        (Action::Cascade, "CASCADE"),
        (Action::SetNull, "SET NULL"),
        (Action::SetDefault, "SET DEFAULT"),
    ];
}

/// A `CHECK` in a statement.
#[derive(Debug, Clone, PartialEq)]
pub struct NewCheck {
    pub name: Option<String>,
    pub condition: Condition,
}

/// The condition of a `CHECK`.
#[derive(Debug, Clone, PartialEq)]
pub struct Condition {
    pub expr: Expr,
    /// The same as it was written.
    pub sql: String,
}

/// A `PRIMARY KEY` or `UNIQUE`, of a column or of the whole table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniqueKey {
    pub columns: Vec<String>,
    pub primary: bool,
}

/// What a statement calls a column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    pub table: Option<String>,
    pub column: String,
}

impl fmt::Display for Name {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(table) = &self.table {
            write!(f, "{table}.")?;
        }
        f.write_str(&self.column)
    }
}

/// An expression.
///
/// `And`, `Or` and `Calculate` hold all the terms of a chain, so the depth of a
/// tree is bounded by the parser's nesting limit however long its chains are.
///
/// `C` identifies a column: by name after parsing, and by its index in the
/// row once the names have been resolved.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr<C = Name> {
    Literal(Exact),
    /// The place, from 0, of a value that the program gives along with the SQL.
    /// It is a literal by the time the names are resolved.
    Parameter(usize),
    Column(C),
    /// The time at which the statement runs, as a `DATE` or `TIMESTAMP`. It is a
    /// literal by then.
    Now(DataType),
    /// `DEFAULT` in place of a value for a column, which is a literal by then
    /// too.
    Default,
    Negate(Box<Expr<C>>),
    Not(Box<Expr<C>>),
    IsNull {
        operand: Box<Expr<C>>,
        negated: bool,
    },
    Compare(CompareOp, Box<Expr<C>>, Box<Expr<C>>),
    And(Vec<Expr<C>>),
    Or(Vec<Expr<C>>),
    /// A first operand, and what is done with it, from left to right.
    Calculate(Box<Expr<C>>, Vec<(Operator, Expr<C>)>),
    Call(Function, Vec<Expr<C>>),
    Cast(Box<Cast<C>>),
    Aggregate(Box<Aggregate<C>>),
    In {
        operand: Box<Expr<C>>,
        list: Vec<Expr<C>>,
        negated: bool,
    },
    Between {
        operand: Box<Expr<C>>,
        low: Box<Expr<C>>,
        high: Box<Expr<C>>,
        negated: bool,
    },
    Like {
        operand: Box<Expr<C>>,
        pattern: Box<Expr<C>>,
        escape: Option<Box<Expr<C>>>,
        negated: bool,
    },
    Case {
        /// What the conditions are compared with. Without it, they are `BOOLEAN`.
        operand: Option<Box<Expr<C>>>,
        /// Conditions and results.
        branches: Vec<(Expr<C>, Expr<C>)>,
        otherwise: Option<Box<Expr<C>>>,
    },
    Subquery(Box<Subquery<C>>),
}

/// A value that is converted to another type.
#[derive(Debug, Clone, PartialEq)]
pub struct Cast<C = Name> {
    pub operand: Expr<C>,
    pub data_type: DataType,
    /// Whether the statement asks for this. Otherwise, the value has to fit the
    /// type as it is.
    pub is_explicit: bool,
}

/// A query in an expression.
#[derive(Debug, Clone, PartialEq)]
pub struct Subquery<C = Name> {
    pub kind: Kind,
    /// What `IN` looks for.
    pub operand: Option<Expr<C>>,
    pub query: Arc<Nested>,
    /// What the query uses of the one around it: the values of its parameters.
    pub outer: Vec<Expr<C>>,
    /// Whether the values that `IN` compares with are converted to `REAL` first.
    pub as_real: bool,
}

/// What an expression uses of a subquery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The value of its only row, or `NULL` without one.
    Value,
    Exists,
    In,
}

/// A value that summarizes the rows of a group.
#[derive(Debug, Clone, PartialEq)]
pub struct Aggregate<C = Name> {
    pub function: Summary,
    /// Whether equal values count only once.
    pub distinct: bool,
    /// `None` is for `COUNT(*)`.
    pub operand: Option<Expr<C>>,
}

impl Expr {
    /// Calls `found` with each column, except in subqueries.
    pub fn for_each_column(&self, found: &mut dyn FnMut(&Name)) {
        if let Expr::Column(name) = self {
            found(name);
        }
        self.for_each_child(&mut |child| child.for_each_column(found));
    }
}

impl<C> Expr<C> {
    /// Whether it depends on the current time, outside of queries in it.
    pub fn uses_time(&self) -> bool {
        let mut found = matches!(self, Expr::Now(_));
        self.for_each_child(&mut |child| found = found || child.uses_time());
        found
    }

    /// Calls `visit` with each direct operand, in the order of the statement.
    pub fn for_each_child<'e>(&'e self, visit: &mut dyn FnMut(&'e Expr<C>)) {
        match self {
            Expr::Literal(_)
            | Expr::Parameter(_)
            | Expr::Column(_)
            | Expr::Now(_)
            | Expr::Default => {}
            Expr::Negate(operand) | Expr::Not(operand) | Expr::IsNull { operand, .. } => {
                visit(operand);
            }
            Expr::Compare(_, left, right) => {
                visit(left);
                visit(right);
            }
            Expr::And(terms) | Expr::Or(terms) | Expr::Call(_, terms) => {
                terms.iter().for_each(visit);
            }
            Expr::Aggregate(aggregate) => aggregate.operand.iter().for_each(visit),
            Expr::Cast(cast) => visit(&cast.operand),
            Expr::Calculate(first, rest) => {
                visit(first);
                rest.iter().for_each(|(_, operand)| visit(operand));
            }
            Expr::In { operand, list, .. } => {
                visit(operand);
                list.iter().for_each(visit);
            }
            Expr::Between {
                operand, low, high, ..
            } => {
                visit(operand);
                visit(low);
                visit(high);
            }
            Expr::Subquery(subquery) => {
                subquery.operand.iter().for_each(&mut *visit);
                subquery.outer.iter().for_each(visit);
            }
            Expr::Like {
                operand,
                pattern,
                escape,
                ..
            } => {
                visit(operand);
                visit(pattern);
                escape.iter().for_each(|escape| visit(escape));
            }
            Expr::Case {
                operand,
                branches,
                otherwise,
            } => {
                operand.iter().for_each(|operand| visit(operand));
                for (condition, result) in branches {
                    visit(condition);
                    visit(result);
                }
                otherwise.iter().for_each(|result| visit(result));
            }
        }
    }

    /// Replaces each direct operand, in the order of the statement, and the
    /// column if this is one.
    ///
    /// What works on expressions recurses through this. Its parts are separate
    /// functions, because without optimizations, a function takes as much of the
    /// stack as all of its branches together.
    pub fn map_children<D>(
        self,
        column: &mut dyn FnMut(C) -> Result<D>,
        map: &mut dyn FnMut(Expr<C>) -> Result<Expr<D>>,
    ) -> Result<Expr<D>> {
        match self {
            Expr::Literal(Exact(value)) => Ok(Expr::Literal(Exact(value))),
            Expr::Parameter(index) => Ok(Expr::Parameter(index)),
            Expr::Now(data_type) => Ok(Expr::Now(data_type)),
            Expr::Default => Ok(Expr::Default),
            Expr::Column(name) => column(name).map(Expr::Column),
            Expr::Negate(operand) => map_box(operand, map).map(Expr::Negate),
            Expr::Not(operand) => map_box(operand, map).map(Expr::Not),
            Expr::IsNull { operand, negated } => map_is_null(operand, negated, map),
            Expr::Compare(op, left, right) => map_compare(op, left, right, map),
            Expr::And(terms) => map_list(terms, map).map(Expr::And),
            Expr::Or(terms) => map_list(terms, map).map(Expr::Or),
            Expr::Calculate(first, rest) => map_calculate(first, rest, map),
            Expr::Call(function, arguments) => map_call(function, arguments, map),
            other => map_others(other, map),
        }
    }
}

type Map<'m, C, D> = &'m mut dyn FnMut(Expr<C>) -> Result<Expr<D>>;

#[expect(clippy::boxed_local, reason = "the box is smaller than what is in it")]
fn map_box<C, D>(expr: Box<Expr<C>>, map: Map<C, D>) -> Result<Box<Expr<D>>> {
    map(*expr).map(Box::new)
}

fn map_option<C, D>(expr: Option<Box<Expr<C>>>, map: Map<C, D>) -> Result<Option<Box<Expr<D>>>> {
    match expr {
        Some(expr) => map_box(expr, map).map(Some),
        None => Ok(None),
    }
}

pub fn map_list<C, D>(list: Vec<Expr<C>>, map: Map<C, D>) -> Result<Vec<Expr<D>>> {
    let mut mapped = Vec::with_capacity(list.len());
    for expr in list {
        mapped.push(map(expr)?);
    }
    Ok(mapped)
}

fn map_is_null<C, D>(operand: Box<Expr<C>>, negated: bool, map: Map<C, D>) -> Result<Expr<D>> {
    let operand = map_box(operand, map)?;
    Ok(Expr::IsNull { operand, negated })
}

fn map_compare<C, D>(
    op: CompareOp,
    left: Box<Expr<C>>,
    right: Box<Expr<C>>,
    map: Map<C, D>,
) -> Result<Expr<D>> {
    let left = map_box(left, map)?;
    Ok(Expr::Compare(op, left, map_box(right, map)?))
}

fn map_calculate<C, D>(
    first: Box<Expr<C>>,
    rest: Vec<(Operator, Expr<C>)>,
    map: Map<C, D>,
) -> Result<Expr<D>> {
    let first = map_box(first, map)?;
    let mut mapped = Vec::with_capacity(rest.len());
    for (operator, operand) in rest {
        mapped.push((operator, map(operand)?));
    }
    Ok(Expr::Calculate(first, mapped))
}

fn map_call<C, D>(function: Function, arguments: Vec<Expr<C>>, map: Map<C, D>) -> Result<Expr<D>> {
    Ok(Expr::Call(function, map_list(arguments, map)?))
}

fn map_subquery<C, D>(subquery: Subquery<C>, map: Map<C, D>) -> Result<Expr<D>> {
    Ok(Expr::Subquery(Box::new(Subquery {
        kind: subquery.kind,
        operand: subquery.operand.map(&mut *map).transpose()?,
        query: subquery.query,
        outer: map_list(subquery.outer, map)?,
        as_real: subquery.as_real,
    })))
}

fn map_others<C, D>(expr: Expr<C>, map: Map<C, D>) -> Result<Expr<D>> {
    Ok(match expr {
        Expr::Aggregate(aggregate) => map_aggregate(*aggregate, map)?,
        Expr::Cast(cast) => map_cast(*cast, map)?,
        Expr::Subquery(subquery) => map_subquery(*subquery, map)?,
        Expr::In {
            operand,
            list,
            negated,
        } => Expr::In {
            operand: map_box(operand, map)?,
            list: map_list(list, map)?,
            negated,
        },
        Expr::Between {
            operand,
            low,
            high,
            negated,
        } => Expr::Between {
            operand: map_box(operand, map)?,
            low: map_box(low, map)?,
            high: map_box(high, map)?,
            negated,
        },
        Expr::Like {
            operand,
            pattern,
            escape,
            negated,
        } => Expr::Like {
            operand: map_box(operand, map)?,
            pattern: map_box(pattern, map)?,
            escape: map_option(escape, map)?,
            negated,
        },
        Expr::Case {
            operand,
            branches,
            otherwise,
        } => Expr::Case {
            operand: map_option(operand, map)?,
            branches: map_branches(branches, map)?,
            otherwise: map_option(otherwise, map)?,
        },
        _ => unreachable!("the caller takes care of the rest"),
    })
}

fn map_aggregate<C, D>(aggregate: Aggregate<C>, map: Map<C, D>) -> Result<Expr<D>> {
    Ok(Expr::Aggregate(Box::new(Aggregate {
        function: aggregate.function,
        distinct: aggregate.distinct,
        operand: aggregate.operand.map(map).transpose()?,
    })))
}

fn map_cast<C, D>(cast: Cast<C>, map: Map<C, D>) -> Result<Expr<D>> {
    Ok(Expr::Cast(Box::new(Cast {
        operand: map(cast.operand)?,
        data_type: cast.data_type,
        is_explicit: cast.is_explicit,
    })))
}

type Branches<C> = Vec<(Expr<C>, Expr<C>)>;

fn map_branches<C, D>(branches: Branches<C>, map: Map<C, D>) -> Result<Branches<D>> {
    let mut mapped = Vec::with_capacity(branches.len());
    for (condition, result) in branches {
        let condition = map(condition)?;
        mapped.push((condition, map(result)?));
    }
    Ok(mapped)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operator {
    Add,
    Subtract,
    Multiply,
    Divide,
    Remainder,
    Concat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Function {
    Abs,
    Coalesce,
    /// `EXTRACT(field FROM time)`
    Extract(Field),
    Length,
    Lower,
    Round,
    Substr,
    ToTimestamp,
    Upper,
}

impl Function {
    /// Those that are called in the usual way.
    const ALL: [Function; 8] = [
        Function::Abs,
        Function::Coalesce,
        Function::Length,
        Function::Lower,
        Function::Round,
        Function::Substr,
        Function::ToTimestamp,
        Function::Upper,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Function::Abs => "ABS",
            Function::Coalesce => "COALESCE",
            Function::Extract(_) => "EXTRACT",
            Function::Length => "LENGTH",
            Function::Lower => "LOWER",
            Function::Round => "ROUND",
            Function::Substr => "SUBSTR",
            Function::ToTimestamp => "TO_TIMESTAMP",
            Function::Upper => "UPPER",
        }
    }

    pub fn find(name: &str) -> Option<Function> {
        let mut all = Function::ALL.into_iter();
        all.find(|function| function.name().eq_ignore_ascii_case(name))
    }
}

/// The function of an aggregate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Summary {
    Avg,
    Count,
    Max,
    Min,
    Sum,
}

impl Summary {
    const ALL: [Summary; 5] = [
        Summary::Avg,
        Summary::Count,
        Summary::Max,
        Summary::Min,
        Summary::Sum,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Summary::Avg => "AVG",
            Summary::Count => "COUNT",
            Summary::Max => "MAX",
            Summary::Min => "MIN",
            Summary::Sum => "SUM",
        }
    }

    pub fn find(name: &str) -> Option<Summary> {
        let mut all = Summary::ALL.into_iter();
        all.find(|function| function.name().eq_ignore_ascii_case(name))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    NotEq,
    Less,
    LessEq,
    Greater,
    GreaterEq,
}
