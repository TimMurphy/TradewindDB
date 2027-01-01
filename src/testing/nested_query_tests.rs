//! Compares random queries over several tables with a simple model: joins,
//! subqueries, `WITH`, combined queries, and changes that use them.
//!
//! A random query is a tree, which is written as SQL, and which the model goes
//! through in the plainest way: a join compares all rows with each other, and a
//! subquery runs each time that its value is needed. All values are whole numbers,
//! but the columns can have any type of number.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::rc::Rc;

use crate::testing::Random;
use crate::testing::sim_disk::SimDisk;
use crate::{Database, QueryResult, Value};

type Number = Option<i64>;
type Row = Vec<Number>;

/// A table in `FROM` has a number that no other one has in the whole query, so
/// `x<number>.c<column>` always means the same.
enum Expr {
    Literal(Number),
    Column(usize, usize),
    Add(Box<Expr>, Box<Expr>),
    Case(Box<Condition>, Box<Expr>, Box<Expr>),
    /// The value of a query with one column and at most one row.
    Query(Box<Query>),
}

enum Condition {
    Compare(Expr, &'static str, Expr),
    IsNull(Expr),
    And(Box<Condition>, Box<Condition>),
    Or(Box<Condition>, Box<Condition>),
    Not(Box<Condition>),
    In(Expr, Box<Query>, bool),
    Exists(Box<Query>),
}

enum Query {
    Select(Select),
    Combined(Box<Query>, Vec<(&'static str, Query)>),
    With(usize, Rc<Query>, Box<Query>),
    /// Sorted by all columns, where `true` means `DESC`, with limit and offset.
    Sorted(Box<Query>, Vec<bool>, Option<(usize, usize)>),
}

struct Select {
    is_distinct: bool,
    columns: Vec<Expr>,
    from: Vec<From>,
    filter: Option<Condition>,
    group: Option<Group>,
}

/// The columns of the query are then those to group by, the aggregates, and
/// `columns`, which only use the ones to group by.
struct Group {
    by: Vec<(usize, usize)>,
    aggregates: Vec<(&'static str, Expr)>,
    having: Option<(&'static str, Expr)>,
}

struct From {
    number: usize,
    source: Source,
    join: Join,
}

enum Source {
    Table(usize),
    Query(Box<Query>),
    Named(usize, Rc<Query>),
}

enum Join {
    Cross(&'static str),
    Inner(Condition),
    Left(Condition),
}

impl Expr {
    fn sql(&self) -> String {
        match self {
            Expr::Literal(None) => "NULL".into(),
            Expr::Literal(Some(number)) => number.to_string(),
            Expr::Column(table, column) => format!("x{table}.c{column}"),
            Expr::Add(a, b) => format!("({} + {})", a.sql(), b.sql()),
            Expr::Case(condition, a, b) => format!(
                "CASE WHEN {} THEN {} ELSE {} END",
                condition.sql(),
                a.sql(),
                b.sql()
            ),
            Expr::Query(query) => format!("({})", query.sql()),
        }
    }
}

impl Condition {
    fn sql(&self) -> String {
        match self {
            Condition::Compare(a, op, b) => format!("{} {op} {}", a.sql(), b.sql()),
            Condition::IsNull(a) => format!("{} IS NULL", a.sql()),
            Condition::And(a, b) => format!("({} AND {})", a.sql(), b.sql()),
            Condition::Or(a, b) => format!("({} OR {})", a.sql(), b.sql()),
            Condition::Not(a) => format!("NOT ({})", a.sql()),
            Condition::In(a, query, is_in) => {
                let not = if *is_in { "" } else { "NOT " };
                format!("{} {not}IN ({})", a.sql(), query.sql())
            }
            Condition::Exists(query) => format!("EXISTS ({})", query.sql()),
        }
    }
}

fn names(prefix: &str, count: usize) -> String {
    let names: Vec<_> = (0..count).map(|i| format!("{prefix}{i}")).collect();
    names.join(", ")
}

impl Query {
    fn width(&self) -> usize {
        match self {
            Query::Select(select) => {
                let group = select.group.as_ref();
                select.columns.len() + group.map_or(0, |g| g.by.len() + g.aggregates.len())
            }
            Query::Combined(first, _) => first.width(),
            Query::With(_, _, query) => query.width(),
            Query::Sorted(_, order, _) => order.len(),
        }
    }

    fn sql(&self) -> String {
        match self {
            Query::Select(select) => select.sql(),
            Query::Combined(first, others) => {
                let mut sql = first.operand();
                for (op, query) in others {
                    sql += &format!(" {op} {}", query.operand());
                }
                sql
            }
            Query::With(name, named, query) => {
                let columns = names("c", named.width());
                let (named, query) = (named.sql(), query.sql());
                format!("WITH n{name} ({columns}) AS ({named}) {query}")
            }
            Query::Sorted(query, order, limit) => {
                let columns = order.iter().enumerate();
                let columns =
                    columns.map(|(i, d)| format!("o{i}{}", if *d { " DESC" } else { "" }));
                let columns: Vec<_> = columns.collect();
                let query = match **query {
                    Query::Sorted(..) => query.operand(),
                    _ => query.sql(),
                };
                let mut sql = format!("{query} ORDER BY {}", columns.join(", "));
                if let Some((limit, offset)) = limit {
                    sql += &format!(" LIMIT {limit} OFFSET {offset}");
                }
                sql
            }
        }
    }

    /// Anything but a plain query needs parentheses next to `UNION`.
    fn operand(&self) -> String {
        match self {
            Query::Select(select) => select.sql(),
            _ => format!("({})", self.sql()),
        }
    }
}

impl Select {
    fn sql(&self) -> String {
        let mut columns = Vec::new();
        if let Some(group) = &self.group {
            columns.extend(group.by.iter().map(|&(t, c)| Expr::Column(t, c).sql()));
            let aggregates = group.aggregates.iter();
            columns.extend(aggregates.map(|(name, e)| format!("{name}({})", e.sql())));
        }
        columns.extend(self.columns.iter().map(Expr::sql));
        for (number, column) in columns.iter_mut().enumerate() {
            *column += &format!(" AS o{number}");
        }
        let distinct = if self.is_distinct { "DISTINCT " } else { "" };
        let mut sql = format!("SELECT {distinct}{}", columns.join(", "));
        for (place, from) in self.from.iter().enumerate() {
            let (source, width) = match &from.source {
                Source::Table(table) => (format!("t{table}"), 3),
                Source::Query(query) => (format!("({})", query.sql()), query.width()),
                Source::Named(name, query) => (format!("n{name}"), query.width()),
            };
            let source = format!("{source} x{} ({})", from.number, names("c", width));
            sql += &match &from.join {
                _ if place == 0 => format!(" FROM {source}"),
                Join::Cross(word) => format!("{word} {source}"),
                Join::Inner(on) => format!(" JOIN {source} ON {}", on.sql()),
                Join::Left(on) => format!(" LEFT JOIN {source} ON {}", on.sql()),
            };
        }
        if let Some(filter) = &self.filter {
            sql += &format!(" WHERE {}", filter.sql());
        }
        if let Some(group) = &self.group {
            if !group.by.is_empty() {
                let by = group.by.iter().map(|&(t, c)| Expr::Column(t, c).sql());
                sql += &format!(" GROUP BY {}", by.collect::<Vec<_>>().join(", "));
            }
            if let Some((op, value)) = &group.having {
                sql += &format!(" HAVING COUNT(*) {op} {}", value.sql());
            }
        }
        sql
    }
}

/// Runs queries slowly.
struct Model {
    tables: Vec<Vec<Row>>,
    /// How many more rows may be looked at, so that no query takes too long.
    steps: Cell<u32>,
}

/// The current row of each table in `FROM`, by its number.
type Current = Vec<Row>;

impl Model {
    fn is_out_of_steps(&self) -> bool {
        self.steps.set(self.steps.get().saturating_sub(1));
        self.steps.get() == 0
    }

    fn value(&self, expr: &Expr, current: &mut Current) -> Number {
        match expr {
            Expr::Literal(number) => *number,
            Expr::Column(table, column) => current[*table][*column],
            Expr::Add(a, b) => Some(self.value(a, current)? + self.value(b, current)?),
            Expr::Case(condition, a, b) => {
                let is_true = self.truth(condition, current) == Some(true);
                self.value(if is_true { a } else { b }, current)
            }
            Expr::Query(query) => self.rows(query, current).first().and_then(|row| row[0]),
        }
    }

    fn truth(&self, condition: &Condition, current: &mut Current) -> Option<bool> {
        match condition {
            Condition::Compare(a, op, b) => {
                let (a, b) = (self.value(a, current), self.value(b, current));
                Some(compare(a?, op, b?))
            }
            Condition::IsNull(a) => Some(self.value(a, current).is_none()),
            Condition::And(a, b) => match (self.truth(a, current), self.truth(b, current)) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (a, b) => a.and(b),
            },
            Condition::Or(a, b) => match (self.truth(a, current), self.truth(b, current)) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (a, b) => a.and(b),
            },
            Condition::Not(a) => self.truth(a, current).map(|a| !a),
            Condition::In(a, query, is_in) => {
                let a = self.value(a, current);
                let rows = self.rows(query, current);
                let found = if rows.is_empty() {
                    Some(false)
                } else if a.is_some() && rows.iter().any(|row| row[0] == a) {
                    Some(true)
                } else if a.is_none() || rows.iter().any(|row| row[0].is_none()) {
                    None
                } else {
                    Some(false)
                };
                found.map(|found| found == *is_in)
            }
            Condition::Exists(query) => Some(!self.rows(query, current).is_empty()),
        }
    }

    fn rows(&self, query: &Query, current: &mut Current) -> Vec<Row> {
        match query {
            Query::Select(select) => self.select(select, current),
            Query::Combined(first, others) => {
                // Parts of `UNION` and `EXCEPT`, each after its `INTERSECT`s.
                let mut parts = vec![("", self.rows(first, current))];
                for (op, query) in others {
                    let rows = self.rows(query, current);
                    if *op == "INTERSECT" {
                        let last = &mut parts.last_mut().unwrap().1;
                        last.retain(|row| rows.contains(row));
                        last.sort();
                        last.dedup();
                    } else {
                        parts.push((op, rows));
                    }
                }
                let mut parts = parts.into_iter();
                let mut result = parts.next().unwrap().1;
                for (op, rows) in parts {
                    match op {
                        "EXCEPT" => result.retain(|row| !rows.contains(row)),
                        _ => result.extend(rows),
                    }
                    if op != "UNION ALL" {
                        result.sort();
                        result.dedup();
                    }
                }
                result
            }
            Query::With(_, _, query) => self.rows(query, current),
            Query::Sorted(query, order, limit) => {
                let mut rows = self.rows(query, current);
                rows.sort_by(|a, b| {
                    let columns = a.iter().zip(b).zip(order);
                    let mut orders = columns.map(|((a, b), is_descending)| match is_descending {
                        true => b.cmp(a),
                        false => a.cmp(b),
                    });
                    orders
                        .find(|o| o.is_ne())
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                let (limit, offset) = limit.unwrap_or((usize::MAX, 0));
                rows.into_iter().skip(offset).take(limit).collect()
            }
        }
    }

    fn select(&self, select: &Select, current: &mut Current) -> Vec<Row> {
        // Each joined row has a row of each table.
        let mut joined: Vec<Vec<Row>> = vec![Vec::new()];
        for (place, from) in select.from.iter().enumerate() {
            let (rows, width) = match &from.source {
                Source::Table(table) => (self.tables[*table].clone(), 3),
                Source::Query(query) => (self.rows(query, current), query.width()),
                Source::Named(_, query) => (self.rows(query, current), query.width()),
            };
            let mut next = Vec::new();
            for left in &joined {
                let before = next.len();
                let with = |right: &Row| left.iter().cloned().chain([right.clone()]).collect();
                set(current, &select.from, left);
                for right in &rows {
                    if self.is_out_of_steps() {
                        return Vec::new();
                    }
                    current[from.number].clone_from(right);
                    let is_kept = match &from.join {
                        _ if place == 0 => true,
                        Join::Cross(_) => true,
                        Join::Inner(on) | Join::Left(on) => self.truth(on, current) == Some(true),
                    };
                    if is_kept {
                        next.push(with(right));
                    }
                }
                if place > 0 && matches!(from.join, Join::Left(_)) && next.len() == before {
                    next.push(with(&vec![None; width]));
                }
            }
            joined = next;
        }
        if let Some(filter) = &select.filter {
            joined.retain(|rows| {
                set(current, &select.from, rows);
                self.truth(filter, current) == Some(true)
            });
        }
        let mut result = Vec::new();
        if let Some(group) = &select.group {
            let mut groups: BTreeMap<Row, Vec<Vec<Row>>> = BTreeMap::new();
            if group.by.is_empty() {
                groups.insert(Vec::new(), Vec::new());
            }
            for rows in joined {
                set(current, &select.from, &rows);
                let key = group.by.iter().map(|&(t, c)| current[t][c]).collect();
                groups.entry(key).or_default().push(rows);
            }
            for (mut row, members) in groups {
                let count = members.len() as i64;
                for (name, argument) in &group.aggregates {
                    let mut values = Vec::new();
                    for rows in &members {
                        set(current, &select.from, rows);
                        values.extend(self.value(argument, current));
                    }
                    let values = values.into_iter();
                    row.push(match *name {
                        "COUNT" => Some(values.count() as i64),
                        "SUM" => values.reduce(|a, b| a + b),
                        "MIN" => values.min(),
                        _ => values.max(),
                    });
                }
                if let Some(rows) = members.first() {
                    set(current, &select.from, rows);
                }
                if let Some((op, value)) = &group.having {
                    let value = self.value(value, current);
                    if !value.is_some_and(|value| compare(count, op, value)) {
                        continue;
                    }
                }
                row.extend(select.columns.iter().map(|e| self.value(e, current)));
                result.push(row);
            }
        } else {
            for rows in joined {
                set(current, &select.from, &rows);
                let row = select.columns.iter().map(|e| self.value(e, current));
                result.push(row.collect());
            }
        }
        if select.is_distinct {
            result.sort();
            result.dedup();
        }
        result
    }
}

fn set(current: &mut Current, from: &[From], rows: &[Row]) {
    for (from, row) in from.iter().zip(rows) {
        current[from.number].clone_from(row);
    }
}

fn compare(a: i64, op: &str, b: i64) -> bool {
    match op {
        "=" => a == b,
        "<>" => a != b,
        "<" => a < b,
        "<=" => a <= b,
        ">" => a > b,
        ">=" => a >= b,
        _ => unreachable!(),
    }
}

/// Makes random queries.
struct Maker {
    random: Random,
    /// The number of the next table in `FROM`, and the next name of `WITH`.
    tables: usize,
    names: usize,
    /// The queries of `WITH` that can be used.
    named: Vec<(usize, Rc<Query>)>,
}

/// The tables in `FROM` that an expression can use, with their width. Those of
/// the innermost query are last.
type Scope = Vec<(usize, usize)>;

impl Maker {
    fn below(&mut self, limit: usize) -> usize {
        self.random.below(limit as u64) as usize
    }

    fn one_in(&mut self, count: usize) -> bool {
        self.below(count) == 0
    }

    fn op(&mut self) -> &'static str {
        ["=", "=", "=", "=", "<>", "<", "<=", ">", ">="][self.below(9)]
    }

    fn column(&mut self, scope: &[(usize, usize)]) -> Expr {
        // Mostly one of the last tables, which are those of the same query.
        let last = scope.len().min(if self.one_in(3) { 9 } else { 2 });
        let (table, width) = scope[scope.len() - 1 - self.below(last)];
        Expr::Column(table, self.below(width))
    }

    /// An expression that is never just `NULL`, whose type isn't known.
    fn expr(&mut self, scope: &Scope, depth: u32) -> Expr {
        match self.below(12) {
            0 if depth > 0 => {
                let condition = Box::new(self.condition(scope, depth - 1));
                let a = Box::new(self.expr(scope, depth - 1));
                Expr::Case(condition, a, Box::new(self.expr(scope, depth - 1)))
            }
            1 | 2 if depth > 0 => {
                let a = Box::new(self.expr(scope, depth - 1));
                Expr::Add(a, Box::new(self.expr(scope, depth - 1)))
            }
            3 | 4 if depth > 0 => self.scalar(scope, depth - 1),
            5 | 6 => Expr::Literal(Some(self.below(8) as i64)),
            _ if scope.is_empty() => Expr::Literal(Some(self.below(8) as i64)),
            _ => self.column(scope),
        }
    }

    fn scalar(&mut self, scope: &Scope, depth: u32) -> Expr {
        let query = if self.one_in(2) {
            let mut select = self.select(scope, 1, depth);
            let (table, width) = {
                let from = &select.from[0];
                (from.number, self.width(&from.source))
            };
            let column = Expr::Column(table, self.below(width));
            let name = ["COUNT", "SUM", "MIN", "MAX"][self.below(4)];
            select.columns.clear();
            select.group = Some(Group {
                by: Vec::new(),
                aggregates: vec![(name, column)],
                having: None,
            });
            Query::Select(select)
        } else {
            let query = Box::new(self.query(scope, 1, depth));
            let offset = self.below(3);
            Query::Sorted(query, vec![self.one_in(2)], Some((1, offset)))
        };
        Expr::Query(Box::new(query))
    }

    fn condition(&mut self, scope: &Scope, depth: u32) -> Condition {
        match self.below(14) {
            0 | 1 if depth > 0 => {
                let a = Box::new(self.condition(scope, depth - 1));
                Condition::And(a, Box::new(self.condition(scope, depth - 1)))
            }
            2 if depth > 0 => {
                let a = Box::new(self.condition(scope, depth - 1));
                Condition::Or(a, Box::new(self.condition(scope, depth - 1)))
            }
            3 if depth > 0 => Condition::Not(Box::new(self.condition(scope, depth - 1))),
            4 | 5 if depth > 0 => {
                let value = self.expr(scope, 0);
                let query = self.query(scope, 1, depth - 1);
                Condition::In(value, Box::new(query), !self.one_in(3))
            }
            6 | 7 if depth > 0 => {
                let width = 1 + self.below(2);
                Condition::Exists(Box::new(self.query(scope, width, depth - 1)))
            }
            8 => Condition::IsNull(self.expr(scope, depth)),
            9 if self.one_in(6) => {
                Condition::Compare(self.expr(scope, 0), "=", Expr::Literal(None))
            }
            _ => {
                let a = self.expr(scope, depth / 2);
                Condition::Compare(a, self.op(), self.expr(scope, depth / 2))
            }
        }
    }

    fn width(&self, source: &Source) -> usize {
        match source {
            Source::Table(_) => 3,
            Source::Query(query) => query.width(),
            Source::Named(_, query) => query.width(),
        }
    }

    fn source(&mut self, outer: &Scope, depth: u32) -> Source {
        match self.below(5) {
            0 if depth > 0 => {
                let width = 1 + self.below(3);
                Source::Query(Box::new(self.query(outer, width, depth - 1)))
            }
            1 | 2 if !self.named.is_empty() => {
                let place = self.below(self.named.len());
                let (name, query) = self.named[place].clone();
                Source::Named(name, query)
            }
            _ => Source::Table(self.below(3)),
        }
    }

    /// A query without groups, which reads at least one table.
    fn select(&mut self, outer: &Scope, width: usize, depth: u32) -> Select {
        let mut scope = outer.clone();
        let mut from = Vec::new();
        for place in 0..[1, 1, 2, 2, 3][self.below(5)] {
            let source = self.source(outer, depth);
            let number = self.tables;
            self.tables += 1;
            scope.push((number, self.width(&source)));
            let join = match self.below(8) {
                _ if place == 0 => Join::Cross(","),
                0 => Join::Cross(" CROSS JOIN"),
                // A comma starts a list, in which the next ones can still be joined.
                1 => Join::Cross(","),
                2..=4 => Join::Inner(self.on(&scope, depth)),
                _ => Join::Left(self.on(&scope, depth)),
            };
            from.push(From {
                number,
                source,
                join,
            });
        }
        let has_filter = self.one_in(2);
        Select {
            is_distinct: self.one_in(5),
            columns: (0..width).map(|_| self.expr(&scope, depth)).collect(),
            from,
            filter: has_filter.then(|| self.condition(&scope, depth)),
            group: None,
        }
    }

    /// A condition for a join, which often compares two tables.
    fn on(&mut self, scope: &Scope, depth: u32) -> Condition {
        if self.one_in(3) {
            return self.condition(scope, depth);
        }
        let split = scope.len() - 1;
        let (a, b) = (self.column(&scope[..split]), self.column(&scope[split..]));
        let equal = Condition::Compare(a, "=", b);
        match self.one_in(3) {
            true => Condition::And(Box::new(equal), Box::new(self.condition(scope, depth))),
            false => equal,
        }
    }

    fn grouped(&mut self, outer: &Scope, width: usize, depth: u32) -> Select {
        let mut select = self.select(outer, 0, depth);
        let mut own = Vec::new();
        for from in &select.from {
            own.push((from.number, self.width(&from.source)));
        }
        let pick = |maker: &mut Maker| {
            let (table, width) = own[maker.below(own.len())];
            (table, maker.below(width))
        };
        let by: Vec<_> = (0..self.below(width + 1)).map(|_| pick(self)).collect();
        let mut aggregates = Vec::new();
        // A subquery can use the columns to group by.
        let has_subquery = depth > 0 && by.len() + 1 < width && !by.is_empty();
        for _ in by.len() + usize::from(has_subquery)..width {
            let (table, column) = pick(self);
            let name = ["COUNT", "SUM", "MIN", "MAX"][self.below(4)];
            aggregates.push((name, Expr::Column(table, column)));
        }
        if has_subquery {
            let (table, column) = by[0];
            let number = self.tables;
            self.tables += 1;
            let compare = Condition::Compare(
                Expr::Column(number, self.below(3)),
                self.op(),
                Expr::Column(table, column),
            );
            let query = Query::Select(Select {
                is_distinct: false,
                columns: Vec::new(),
                from: vec![From {
                    number,
                    source: Source::Table(self.below(3)),
                    join: Join::Cross(","),
                }],
                filter: Some(compare),
                group: Some(Group {
                    by: Vec::new(),
                    aggregates: vec![("SUM", Expr::Column(number, 1))],
                    having: None,
                }),
            });
            select.columns.push(Expr::Query(Box::new(query)));
        }
        let having = self.one_in(3).then(|| (self.op(), self.expr(outer, depth)));
        select.group = Some(Group {
            by,
            aggregates,
            having,
        });
        select
    }

    fn query(&mut self, outer: &Scope, width: usize, depth: u32) -> Query {
        match self.below(12) {
            0 | 1 if depth > 0 => {
                let first = Box::new(self.query(outer, width, depth - 1));
                let mut others = Vec::new();
                for _ in 0..1 + self.below(2) {
                    let op = ["UNION", "UNION ALL", "INTERSECT", "EXCEPT"][self.below(4)];
                    others.push((op, self.query(outer, width, depth - 1)));
                }
                Query::Combined(first, others)
            }
            2 if depth > 0 => {
                let named_width = 1 + self.below(3);
                let named = Rc::new(self.query(&Scope::new(), named_width, depth - 1));
                let name = self.names;
                self.names += 1;
                self.named.push((name, named.clone()));
                // Parentheses aren't allowed between `WITH` and `SELECT` here, and
                // the names end with this query.
                let select = self.select(outer, width, depth);
                self.named.pop();
                Query::With(name, named, Box::new(Query::Select(select)))
            }
            3 => {
                let query = Query::Select(self.select(outer, width, depth));
                self.sorted(query)
            }
            4 | 5 => Query::Select(self.grouped(outer, width, depth)),
            _ => Query::Select(self.select(outer, width, depth)),
        }
    }

    fn sorted(&mut self, query: Query) -> Query {
        let order = (0..query.width()).map(|_| self.one_in(3)).collect();
        let limit = (!self.one_in(3)).then(|| (self.below(12), self.below(4)));
        Query::Sorted(Box::new(query), order, limit)
    }
}

fn run(db: &mut Database, sql: &str) -> crate::Result<Vec<Row>> {
    let QueryResult::Rows { rows, .. } = db.execute(sql)? else {
        panic!("{sql} gives no rows");
    };
    let number = |value| match value {
        Value::Integer(number) => Some(number),
        Value::Real(number) if number.fract() == 0.0 => Some(number as i64),
        Value::Decimal(number) if number.is_whole() => number.to_integer(),
        Value::Null => None,
        other => panic!("{other:?} in {sql}"),
    };
    let row = |row: Vec<Value>| row.into_iter().map(number).collect();
    Ok(rows.into_iter().map(row).collect())
}

#[derive(Debug, Default)]
struct Counts {
    queries: u32,
    rows: usize,
    empty: u32,
    with_files: u32,
    too_slow: u32,
    too_large: u32,
    changes: u32,
}

fn compare_with_model(seed: u64, counts: &mut Counts) {
    let mut maker = Maker {
        random: Random::new(seed),
        tables: 0,
        names: 0,
        named: Vec::new(),
    };
    let disk = SimDisk::new();
    let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
    let mut model = Model {
        tables: vec![Vec::new(); 3],
        steps: Cell::new(0),
    };
    let keys = [0; 3].map(|_| maker.one_in(2));
    let mut types = Vec::new();
    for (table, has_key) in keys.into_iter().enumerate() {
        let key = if has_key { " PRIMARY KEY" } else { "" };
        let [id, a, b] =
            [(); 3].map(|()| ["INTEGER", "INTEGER", "REAL", "DECIMAL(14, 1)"][maker.below(4)]);
        db.execute(&format!(
            "CREATE TABLE t{table} (id {id}{key}, a {a}, b {b})"
        ))
        .unwrap();
        types.push([id, a, b]);
        for (number, columns) in ["a", "a, b", "b"].iter().enumerate() {
            if maker.one_in(3) {
                db.execute(&format!(
                    "CREATE INDEX i{table}{number} ON t{table} ({columns})"
                ))
                .unwrap();
            }
        }
    }
    for is_own in [false, true] {
        if is_own {
            // From here on, the changes are only in memory.
            db.execute("BEGIN").unwrap();
        }
        for table in 0..3 {
            for number in 0..maker.below(9) {
                let id = Some(number as i64 + if is_own { 1_000_000 } else { 0 });
                let mut value = || (!maker.one_in(8)).then(|| maker.below(8) as i64);
                insert(&mut db, &mut model, table, vec![id, value(), value()]);
            }
        }
        for _ in 0..25 {
            (maker.tables, maker.names) = (0, 0);
            let width = 1 + maker.below(3);
            let mut query = maker.query(&Scope::new(), width, 3);
            let is_sorted = maker.one_in(3) && !matches!(query, Query::Sorted(..));
            if is_sorted {
                query = maker.sorted(query);
            }
            let sql = query.sql();
            model.steps.set(30_000);
            let mut expected = model.rows(&query, &mut vec![Row::new(); maker.tables]);
            if model.steps.get() == 0 {
                counts.too_slow += 1;
                continue;
            }
            let memory = [0, 300, 2000, 1 << 20][maker.below(4)];
            db.pager.set_memory(memory);
            let before = disk.temporary_blocks();
            let mut found = match run(&mut db, &sql) {
                Ok(found) => found,
                Err(error) if is_too_large(&error) => {
                    counts.too_large += 1;
                    if is_own {
                        // The error has ended the transaction.
                        return;
                    }
                    continue;
                }
                Err(error) => panic!("seed {seed}: {sql}: {error}"),
            };
            counts.with_files += u32::from(disk.temporary_blocks() > before);
            if !is_sorted {
                expected.sort();
                found.sort();
            }
            assert!(
                found == expected,
                "seed {seed}, memory {memory}: {sql}\n{found:?}\n{expected:?}\n{:?}",
                model.tables
            );
            counts.queries += 1;
            counts.rows += found.len();
            counts.empty += u32::from(found.is_empty());
            if maker.one_in(4) {
                let table = maker.below(3);
                if change(
                    &mut db,
                    &mut model,
                    (table, types[table]),
                    width,
                    &sql,
                    found,
                ) {
                    counts.changes += 1;
                } else if is_own {
                    return;
                }
            }
        }
    }
}

/// Whether a query is refused because of the limits for its size.
fn is_too_large(error: &crate::Error) -> bool {
    let error = error.to_string();
    error.contains("can join up to 64 tables") || error.contains("nested too deeply")
}

fn insert(db: &mut Database, model: &mut Model, table: usize, row: Row) {
    let values: Vec<_> = row.iter().map(|v| Expr::Literal(*v).sql()).collect();
    db.execute(&format!(
        "INSERT INTO t{table} VALUES ({})",
        values.join(", ")
    ))
    .unwrap();
    model.tables[table].push(row);
}

/// Changes a table with a query that has given the rows `found`, and may read
/// the same table. Only the values before the change count. Returns whether the
/// statement isn't too large.
fn change(
    db: &mut Database,
    model: &mut Model,
    (table, [id, a, b]): (usize, [&str; 3]),
    width: usize,
    sql: &str,
    found: Vec<Row>,
) -> bool {
    let mut rows = model.tables[table].clone();
    let before = rows.len();
    let (sql, count) = match width {
        1 => {
            let count_is = |row: &Row| found.iter().filter(|f| f[0] == row[1]).count() as i64;
            let has = |row: &Row| row[1].is_some() && count_is(row) > 0;
            let mut count = 0;
            for row in rows.iter_mut().filter(|row| has(row)) {
                row[2] = Some(count_is(row));
                count += 1;
            }
            let matching = format!("(SELECT COUNT(*) FROM ({sql}) q (v) WHERE v = t{table}.a)");
            let sql = format!("UPDATE t{table} SET b = {matching} WHERE a IN ({sql})");
            (sql, count)
        }
        2 => {
            rows.retain(|row| !found.iter().any(|f| f[0].is_some() && f[..] == row[1..]));
            let sql = format!(
                "DELETE FROM t{table} WHERE EXISTS
                     (SELECT 1 FROM ({sql}) q (v, w) WHERE v = t{table}.a AND
                      (w = t{table}.b OR w IS NULL AND t{table}.b IS NULL))"
            );
            (sql, before - rows.len())
        }
        _ => {
            // New ids, so that there are no duplicates in a key.
            let last = rows.iter().filter_map(|row| row[0]).max().unwrap_or(0);
            let mut new: BTreeMap<i64, Row> = BTreeMap::new();
            for row in &found {
                let Some(id) = row[0] else { continue };
                let new = new.entry(id).or_insert_with(|| row.clone());
                new[0] = Some(last + 1 + id);
                new[1] = new[1].into_iter().chain(row[1]).min();
                new[2] = new[2].max(row[2]);
            }
            let sql = format!(
                "INSERT INTO t{table}
                     SELECT CAST(v + 1 + (SELECT COALESCE(MAX(id), 0) FROM t{table}) AS {id}),
                         CAST(MIN(w) AS {a}), CAST(MAX(x) AS {b})
                     FROM ({sql}) q (v, w, x) WHERE v IS NOT NULL GROUP BY v ORDER BY v LIMIT 4"
            );
            let new: Vec<_> = new.into_values().take(4).collect();
            rows.extend_from_slice(&new);
            (sql, new.len())
        }
    };
    match db.execute(&sql) {
        Ok(
            QueryResult::Inserted(changed)
            | QueryResult::Updated(changed)
            | QueryResult::Deleted(changed),
        ) => assert_eq!(changed as usize, count, "{sql}"),
        Err(error) if is_too_large(&error) => return false,
        other => panic!("{sql}: {other:?}"),
    }
    model.tables[table] = rows;
    true
}

#[test]
fn queries_over_several_tables_agree_with_a_simple_model() {
    let mut counts = Counts::default();
    for seed in 0..100 {
        compare_with_model(seed, &mut counts);
    }
    assert!(
        counts.queries > 4000
            && counts.rows > 15_000
            && counts.empty < counts.queries * 6 / 10
            && counts.with_files > 1000
            && counts.changes > 1000
            && counts.too_slow + counts.too_large < 600,
        "{counts:?}"
    );
}
