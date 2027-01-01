//! Decides in which order to join the tables of a query, and when to check which
//! part of its conditions.
//!
//! Conditions are split into the terms that are joined by `AND`. Each is checked
//! as soon as all the tables that it is about are there, so that few rows are
//! joined. Only terms that can fail, such as a division, aren't checked before
//! those that the statement has before them, because these may be there to avoid
//! that.

use std::ops::Range;
use std::sync::Arc;

use crate::catalog::{Catalog, Index};
use crate::changes;
use crate::combine;
use crate::error::Result;
use crate::expr::{self, ExprType};
use crate::join::{Input, Join, Right, Spread};
use crate::nested::{self, has_subquery};
use crate::query::{self, Filter, Read, Source, Step};
use crate::scope::{Scope, columns_of};
use crate::sql::ast::{CompareOp, Expr, From, Function, Item, JoinCondition, Joined, Select};
use crate::value::DataType;
use crate::views;

/// A table of a query, and how it is joined with the ones before it.
pub struct Part {
    pub input: Input,
    /// What a partner for the rows so far has to meet, if these stay without one.
    condition: Option<Expr<usize>>,
    /// Whether rows stay that have no partner in this table.
    keep: bool,
    /// The places of its columns.
    columns: Range<usize>,
    /// What else has to be true once it is there, because of queries in `FROM`
    /// that have become a part of this one.
    filters: Vec<Expr<usize>>,
}

/// The tables in `FROM`. A joined row has the columns of all of them.
pub struct Bound {
    /// The names that the statement can use.
    pub scope: Scope,
    pub parts: Vec<Part>,
    /// The types of the columns in a joined row.
    pub types: Vec<ExprType>,
    /// What each of the columns in `scope` is in a joined row.
    columns: Vec<Expr<usize>>,
}

impl Bound {
    /// Makes an expression use the columns of the joined rows, rather than those
    /// in `scope`.
    pub fn place(&self, expr: Expr<usize>) -> Result<Expr<usize>> {
        match self.is_plain() {
            true => Ok(expr),
            false => replace_columns(expr, &self.columns),
        }
    }

    /// Whether there is no difference between the two kinds of columns.
    fn is_plain(&self) -> bool {
        let mut columns = self.columns.iter().enumerate();
        columns.all(|(place, expr)| matches!(expr, Expr::Column(other) if *other == place))
    }

    /// Takes the conditions that are left if there is only one table.
    pub fn take_filters(&mut self) -> Vec<Expr<usize>> {
        let parts = self.parts.iter_mut();
        parts
            .flat_map(|part| std::mem::take(&mut part.filters))
            .collect()
    }
}

fn replace_columns(expr: Expr<usize>, columns: &[Expr<usize>]) -> Result<Expr<usize>> {
    match expr {
        Expr::Column(column) => Ok(columns[column].clone()),
        expr => expr.map_children(&mut Ok, &mut |child| replace_columns(child, columns)),
    }
}

/// Which queries in `FROM` can become a part of the one around them, so that
/// their tables are joined with the others, and indexes can be used for
/// conditions on their results.
#[derive(Clone, Copy)]
struct Allowed {
    /// Those that calculate something from the columns of their tables. Only one
    /// of several that are inside of each other may, since expressions could
    /// become very large otherwise.
    calculated: bool,
    /// Those with several tables.
    joins: bool,
    /// Those with a `LEFT JOIN`. Before it, other tables couldn't be joined
    /// through a condition on what is to the right of it.
    left_joins: bool,
    /// Those with conditions or calculations that can fail. Next to other tables,
    /// these would have to wait for the conditions of other ones, so they
    /// couldn't keep rows out early, or be used for hash tables.
    failing: bool,
}

impl Allowed {
    const ALL: Allowed = Allowed {
        calculated: true,
        joins: true,
        left_joins: true,
        failing: true,
    };

    /// To the right of a `LEFT JOIN`. Without a partner, all columns have to be
    /// `NULL`, and the conditions become a part of the one for the join.
    const KEEP: Allowed = Allowed {
        calculated: false,
        joins: false,
        left_joins: false,
        failing: false,
    };
}

/// The largest expression that is calculated in each place where its column is
/// used, rather than once.
const SMALL: usize = 10;

/// Whether a query can become a part of the one around it, and if so, which ones
/// in its own `FROM` still can.
fn merge(joined: &Joined, mut allowed: Allowed) -> Option<Allowed> {
    let From::Query(query) = &joined.table else {
        return None;
    };
    let is_plain = !query.distinct
        && query.group.is_empty()
        && query.group_filter.is_none()
        && query.order.is_empty()
        && query.limit.is_none()
        && query.offset.is_none();
    if joined.keep {
        allowed = Allowed::KEEP;
    }
    let tables = &query.tables;
    if !is_plain || tables.is_empty() || tables.len() > 1 && !allowed.joins {
        return None;
    }
    let conditions = tables.iter().filter_map(|joined| match &joined.condition {
        JoinCondition::On(condition) => Some(condition),
        _ => None,
    });
    if tables.iter().any(|joined| joined.keep) && !allowed.left_joins
        || conditions.chain(&query.filter).any(can_fail) && !allowed.failing
    {
        return None;
    }
    let mut calculates = false;
    for item in &query.items {
        if let Item::Expr(expr, _) = item
            && !matches!(expr, Expr::Column(_))
        {
            calculates = true;
            if !allowed.calculated
                || size(expr).is_none_or(|size| size > SMALL)
                || can_fail(expr) && !allowed.failing
            {
                return None;
            }
        }
    }
    allowed.calculated = allowed.calculated && !calculates;
    Some(allowed)
}

/// How many parts an expression has, or `None` if it can't be anywhere else.
fn size(expr: &Expr) -> Option<usize> {
    if matches!(expr, Expr::Subquery(_) | Expr::Aggregate(_)) {
        return None;
    }
    let mut total = Some(1);
    expr.for_each_child(&mut |child| {
        total = total.and_then(|total| Some(total + size(child)?));
    });
    total
}

/// The names of a query's columns, without their types.
fn names_of(catalog: &Catalog, query: &Select) -> Result<Vec<(String, ExprType)>> {
    let scope = self::scope(catalog, &query.tables)?;
    let mut columns = Vec::new();
    for item in &query.items {
        match item {
            Item::Expr(_, name) => columns.push((name.clone(), None)),
            Item::All(table) => {
                let all = scope.all(table.as_deref())?.into_iter();
                columns.extend(all.map(|(_, name)| (name.to_string(), None)));
            }
        }
    }
    Ok(columns)
}

/// Gives the first columns of a table other names.
fn rename(
    mut columns: Vec<(String, ExprType)>,
    names: &[String],
    table: &str,
) -> Result<Vec<(String, ExprType)>> {
    // Dropped ones have none.
    let has_name = |column: &&mut (String, ExprType)| !column.0.is_empty();
    let count = columns.iter_mut().filter(has_name).count();
    if names.len() > count {
        return Err(views::too_many_names(names.len(), table, count));
    }
    for (column, name) in columns.iter_mut().filter(has_name).zip(names) {
        column.0.clone_from(name);
    }
    Ok(columns)
}

/// The names of the columns in `FROM`, without their types.
pub fn scope(catalog: &Catalog, tables: &[Joined]) -> Result<Scope> {
    let mut scope = Scope::default();
    for joined in tables {
        let columns = match &joined.table {
            From::Table(table) => columns_of(catalog.table(table)?),
            From::Listed(listed) => listed.columns_of(catalog.listed(listed)?),
            From::Query(query) => names_of(catalog, query)?,
            From::Combined(_, queries) => names_of(catalog, &queries[0])?,
        };
        let columns = rename(columns, &joined.columns, &joined.name)?;
        scope.add(columns, &joined.name)?;
        if let JoinCondition::Using(names) = &joined.condition {
            scope.join_using(names)?;
        }
    }
    Ok(scope)
}

/// Finds the tables in `FROM`, and the columns that their conditions are about.
pub fn bind(source: &mut Source, tables: Vec<Joined>) -> Result<Bound> {
    bind_tables(source, tables, Allowed::ALL)
}

fn bind_tables(source: &mut Source, tables: Vec<Joined>, mut allowed: Allowed) -> Result<Bound> {
    allowed.failing = allowed.failing && tables.len() == 1;
    let mut bound = Bound {
        scope: Scope::default(),
        parts: Vec::with_capacity(tables.len()),
        types: Vec::new(),
        columns: Vec::new(),
    };
    for mut joined in tables {
        let first = bound.parts.len();
        let condition = std::mem::replace(&mut joined.condition, JoinCondition::None);
        let keep = joined.keep;
        match merge(&joined, allowed) {
            Some(allowed) => add_query(source, &mut bound, joined, allowed)?,
            None => add_part(source, &mut bound, joined)?,
        }
        allowed.left_joins = false;
        let condition = bind_condition(source, &mut bound.scope, condition)?;
        let condition = condition
            .map(|condition| bound.place(condition))
            .transpose()?;
        let parts = &mut bound.parts[first..];
        match parts {
            [part] if keep => {
                // What the query in FROM has for its rows comes first.
                let mut terms = std::mem::take(&mut part.filters);
                terms.extend(condition);
                (part.keep, part.condition) = (true, all(terms));
            }
            [.., last] => last.filters.extend(condition),
            [] => {}
        }
    }
    Ok(bound)
}

/// Adds a query in `FROM` by adding its tables.
fn add_query(
    source: &mut Source,
    bound: &mut Bound,
    joined: Joined,
    allowed: Allowed,
) -> Result<()> {
    let From::Query(query) = joined.table else {
        unreachable!("only queries are merged");
    };
    let inner = bind_tables(source, query.tables, allowed)?;
    let start = bound.types.len();
    let to_outer = |expr: Expr<usize>| shift(inner.place(expr)?, &|column| column + start);
    let resolve = |name: &_| inner.scope.resolve(name);
    let (mut names, mut columns) = (Vec::new(), Vec::new());
    for item in query.items {
        match item {
            Item::All(table) => {
                for (place, name) in inner.scope.all(table.as_deref())? {
                    names.push((name.to_string(), inner.scope.data_type(place)));
                    columns.push(to_outer(Expr::Column(place))?);
                }
            }
            Item::Expr(expr, name) => {
                let (expr, data_type) = expr::bind_with_aggregates(expr, &resolve)?;
                names.push((name, data_type));
                columns.push(to_outer(expr)?);
            }
        }
    }
    let filter = match query.filter {
        Some(filter) => {
            let filter = nested::prepare(source, filter, &inner.scope)?;
            let filter = expr::bind_as(filter, DataType::Boolean, "WHERE", &resolve)?;
            Some(to_outer(filter)?)
        }
        None => None,
    };
    let names = rename(names, &joined.columns, &joined.name)?;
    bound.scope.add(names, &joined.name)?;
    bound.columns.extend(columns);
    bound.types.extend(inner.types);
    for mut part in inner.parts {
        let to_outer = |expr| shift(expr, &|column| column + start);
        part.condition = part.condition.map(to_outer).transpose()?;
        part.filters = part
            .filters
            .into_iter()
            .map(to_outer)
            .collect::<Result<_>>()?;
        part.columns = part.columns.start + start..part.columns.end + start;
        bound.parts.push(part);
    }
    let last = bound.parts.last_mut().expect("the query has tables");
    last.filters.extend(filter);
    Ok(())
}

/// Adds anything else in `FROM`.
fn add_part(source: &mut Source, bound: &mut Bound, joined: Joined) -> Result<()> {
    let mut watched = None;
    let (input, columns) = match joined.table {
        From::Table(table) => {
            let table = source.catalog.table(&table)?;
            (Input::Table(table.clone()), columns_of(table))
        }
        From::Listed(listed) => {
            let table = source.catalog.listed(&listed)?;
            let columns = listed.columns_of(table);
            watched = Some(listed);
            (Input::Table(table.clone()), columns)
        }
        From::Query(query) => {
            let rows = nested::estimate_rows(source, &query)?;
            let query = query::plan(source, *query)?;
            let columns = query.columns.into_iter().zip(query.types).collect();
            let step = Some(query.step);
            (Input::Query { step, rows }, columns)
        }
        From::Combined(operator, queries) => combine::bind(source, operator, queries)?,
    };
    let columns = rename(columns, &joined.columns, &joined.name)?;
    let start = bound.types.len();
    bound
        .types
        .extend(columns.iter().map(|(_, data_type)| *data_type));
    let places = start..bound.types.len();
    bound.scope.add(columns, &joined.name)?;
    if let Some(listed) = watched {
        bound.scope.watch(listed);
    }
    bound.columns.extend(places.clone().map(Expr::Column));
    bound.parts.push(Part {
        input,
        condition: None,
        keep: false,
        columns: places,
        filters: Vec::new(),
    });
    Ok(())
}

/// Finds the columns of the condition for the last table in `scope`.
fn bind_condition(
    source: &mut Source,
    scope: &mut Scope,
    condition: JoinCondition,
) -> Result<Option<Expr<usize>>> {
    Ok(match condition {
        JoinCondition::None => None,
        JoinCondition::On(condition) => {
            let condition = nested::prepare(source, condition, scope)?;
            let resolve = |name: &_| scope.resolve(name);
            Some(expr::bind_as(condition, DataType::Boolean, "ON", &resolve)?)
        }
        JoinCondition::Using(names) => {
            let mut terms = Vec::with_capacity(names.len());
            for (left, right) in scope.join_using(&names)? {
                let types = [left, right].map(|place| scope.data_type(place));
                expr::check_comparable(types[0], types[1])?;
                let [left, right] = [left, right].map(|place| Box::new(Expr::Column(place)));
                let mut term = Expr::Compare(CompareOp::Eq, left, right);
                expr::convert_operands(&mut term, &types);
                terms.push(term);
            }
            Some(Expr::And(terms))
        }
    })
}

/// Tables of a query, with one bit for each. There are at most 64.
type Tables = u64;

/// One of the conditions that all have to be true.
struct Term {
    expr: Expr<usize>,
    tables: Tables,
}

/// When to check the terms: on the rows of each table by itself, while it is
/// joined, and after that.
#[derive(Default, Clone)]
struct Checks {
    alone: Vec<Expr<usize>>,
    joining: Vec<Expr<usize>>,
    after: Vec<Expr<usize>>,
}

/// Joins at least one table, and keeps the rows that meet the condition. They
/// have the columns of all tables, in the order of the statement. What neither the
/// conditions nor `used` have of a table may be `NULL`.
pub fn join(
    source: &mut Source,
    mut parts: Vec<Part>,
    filter: Option<Expr<usize>>,
    mut used: Vec<bool>,
    types: &[ExprType],
) -> Result<Box<dyn Step>> {
    let mut terms = Vec::new();
    let mut checks = vec![Checks::default(); parts.len()];
    for place in 0..parts.len() {
        if let Some(condition) = parts[place].condition.take() {
            let mut own = Vec::new();
            split(condition, &parts, &mut own);
            let Checks { alone, joining, .. } = &mut checks[place];
            for term in own {
                let is_alone = term.tables | 1 << place == 1 << place;
                match is_alone && (joining.is_empty() || !can_fail(&term.expr)) {
                    true => alone.push(term.expr),
                    false => joining.push(term.expr),
                }
            }
        }
        for filter in std::mem::take(&mut parts[place].filters) {
            split(filter, &parts, &mut terms);
        }
    }
    if let Some(filter) = filter {
        split(filter, &parts, &mut terms);
    }

    let own = checks.iter().flat_map(|c| c.alone.iter().chain(&c.joining));
    for expr in own.chain(terms.iter().map(|term| &term.expr)) {
        expr::add_columns(expr, &mut used);
    }
    let terms = cheap_terms_first(terms, |term| &term.expr);
    let (order, first_rows) = find_order(source, &parts, &terms, &checks)?;
    // Where a term is that the statement has before a later one.
    let mut latest = 0;
    for Term { expr, tables } in terms {
        let places = (0..order.len()).filter(|&place| tables >> order[place] & 1 == 1);
        let mut place = places.max().unwrap_or(0);
        let can_fail = can_fail(&expr);
        if can_fail {
            place = place.max(latest);
        }
        latest = latest.max(place);
        let table = order[place];
        let checks = &mut checks[table];
        if parts[table].keep {
            checks.after.push(expr);
        } else if place == 0 || tables == 1 << table && (checks.joining.is_empty() || !can_fail) {
            checks.alone.push(expr);
        } else {
            checks.joining.push(expr);
        }
    }

    let width = types.len();
    let mut joined: Option<Box<dyn Step>> = None;
    for &place in &order {
        let Checks {
            alone,
            joining,
            after,
        } = std::mem::take(&mut checks[place]);
        let Part {
            input,
            keep,
            columns,
            ..
        } = &mut parts[place];
        let Range { start, end } = *columns;
        let used: Arc<[bool]> = used[start..end].into();
        let alone = alone
            .into_iter()
            .map(|term| shift(term, &|column| column - start));
        let mut alone = alone.collect::<Result<Vec<_>>>()?;
        let step: Box<dyn Step> = match joined.take() {
            None => {
                let input: Box<dyn Step> = match input {
                    Input::Table(table) => Box::new(Read::new(table, all(alone), used)),
                    Input::Query { step, .. } => {
                        let input = step.take().expect("it is only used here");
                        keep_rows(input, alone)
                    }
                };
                match end - start == width {
                    true => input,
                    false => Box::new(Spread {
                        input,
                        start,
                        width,
                        row: Vec::new(),
                    }),
                }
            }
            Some(left) => {
                let input = match input {
                    Input::Table(table) => Input::Table(table.clone()),
                    Input::Query { step, rows } => Input::Query {
                        step: step
                            .take()
                            .map(|step| keep_rows(step, std::mem::take(&mut alone))),
                        rows: *rows,
                    },
                };
                let right = Right::new(input, alone, start..end, used);
                // Only the first table's number of rows is more than a guess.
                let left_rows = first_rows.filter(|_| place == order[1]);
                Box::new(Join::new(left, right, joining, *keep, types, left_rows)?)
            }
        };
        joined = Some(keep_rows(step, after));
    }
    Ok(joined.expect("there is a table"))
}

/// Keeps the rows for which all terms are true.
fn keep_rows(input: Box<dyn Step>, terms: Vec<Expr<usize>>) -> Box<dyn Step> {
    match all(terms) {
        None => input,
        Some(filter) => Box::new(Filter {
            input,
            filter,
            what: "rows that meet the condition",
        }),
    }
}

/// Moves terms before the first one with a subquery, unless they can fail.
fn cheap_terms_first<T>(mut terms: Vec<T>, expr: impl Fn(&T) -> &Expr<usize>) -> Vec<T> {
    let place = terms.iter().position(|term| has_subquery(expr(term)));
    if let Some(place) = place {
        let rest = terms.split_off(place);
        let (cheap, rest): (Vec<_>, Vec<_>) =
            rest.into_iter().partition(|term| !can_fail(expr(term)));
        terms.extend(cheap);
        terms.extend(rest);
    }
    terms
}

/// Does the same with the terms of a condition.
pub fn cheap_first(condition: Expr<usize>) -> Expr<usize> {
    match condition {
        Expr::And(terms) => Expr::And(cheap_terms_first(terms, |term| term)),
        other => other,
    }
}

/// Joins terms with `AND`. Those of one that is among them become terms too.
pub fn all(terms: Vec<Expr<usize>>) -> Option<Expr<usize>> {
    let terms = terms.into_iter().flat_map(|term| match term {
        Expr::And(terms) => terms,
        term => vec![term],
    });
    let mut terms: Vec<_> = terms.collect();
    match terms.len() {
        0 => None,
        1 => terms.pop(),
        _ => Some(Expr::And(terms)),
    }
}

/// Makes an expression use the columns at other places.
fn shift(expr: Expr<usize>, place: &dyn Fn(usize) -> usize) -> Result<Expr<usize>> {
    expr.map_children(&mut |column| Ok(place(column)), &mut |child| {
        shift(child, place)
    })
}

/// Adds the terms of a condition.
fn split(condition: Expr<usize>, parts: &[Part], terms: &mut Vec<Term>) {
    match condition {
        Expr::And(list) => list.into_iter().for_each(|term| split(term, parts, terms)),
        expr => {
            let tables = tables_of(&expr, parts);
            terms.push(Term { expr, tables });
        }
    }
}

/// The tables that an expression is about.
fn tables_of(expr: &Expr<usize>, parts: &[Part]) -> Tables {
    let mut tables = match expr {
        Expr::Column(column) => 1 << parts.partition_point(|part| part.columns.end <= *column),
        _ => 0,
    };
    expr.for_each_child(&mut |child| tables |= tables_of(child, parts));
    tables
}

/// Whether there can be an error when an expression is evaluated. As long as the
/// names aren't resolved, this misses integers that turn out to be too large for
/// a `REAL` in `CASE` or `COALESCE`. No error comes up for rows that aren't needed
/// then.
pub fn can_fail<C>(expr: &Expr<C>) -> bool {
    let mut can_fail = match expr {
        Expr::Calculate(..) | Expr::Negate(_) | Expr::Cast(_) | Expr::Subquery(_) => true,
        Expr::Call(function, _) => {
            matches!(
                function,
                Function::Abs | Function::Round | Function::Substr | Function::ToTimestamp
            )
        }
        Expr::Like { escape, .. } => escape.is_some(),
        _ => false,
    };
    expr.for_each_child(&mut |child| can_fail = can_fail || self::can_fail(child));
    can_fail
}

/// How many different values to expect in a column that isn't unique.
const DIFFERENT: f64 = 200.0;

/// What is known about the rows of a table. All of it is a guess, because there
/// are no statistics.
struct Estimate {
    /// How many there are.
    all: f64,
    /// How many meet the conditions that are only about this table.
    found: f64,
}

/// Picks the order in which to join the tables: first the one of which the
/// fewest rows are needed, then always the one that leads to the fewest rows.
/// Tables for which that is the same stay in their order. `LEFT JOIN`s keep
/// their places, and tables aren't moved past them.
///
/// Also returns about how many rows the first table has, if all of them are joined, which
/// is known from its tree and not a guess about a condition.
fn find_order(
    source: &mut Source,
    parts: &[Part],
    terms: &[Term],
    checks: &[Checks],
) -> Result<(Vec<usize>, Option<u64>)> {
    if let [_] = parts {
        return Ok((vec![0], None));
    }
    let mut tables = Vec::with_capacity(parts.len());
    for (place, part) in parts.iter().enumerate() {
        let all = match &part.input {
            Input::Table(table) => changes::estimate_rows(source, table)? as f64,
            Input::Query { rows, .. } => *rows,
        };
        let all = all.max(1.0);
        let own = terms.iter().filter(|term| term.tables == 1 << place);
        let own = own.filter(|_| !part.keep).map(|term| &term.expr);
        let own = own.chain(&checks[place].alone);
        let found = (all * share(part, all, own)).max(1.0);
        tables.push(Estimate { all, found });
    }
    let mut order = Vec::with_capacity(parts.len());
    let mut done = 0;
    for run in parts.chunk_by(|_, next| !next.keep) {
        let first = order.len();
        let mut left: Vec<usize> = (first..first + run.len()).collect();
        // Only a run after the first one begins with a LEFT JOIN.
        let mut is_fixed = run[0].keep;
        while !left.is_empty() {
            let mut best: Option<(usize, bool, f64)> = None;
            for (at, &place) in left.iter().enumerate() {
                let (is_joined, rows) = add(parts, &tables, terms, done, place);
                let found = (at, is_joined || rows <= 1.0, rows);
                if best.is_none_or(|best| (!found.1, found.2) < (!best.1, best.2)) {
                    best = Some(found);
                }
                if is_fixed {
                    break;
                }
            }
            let (at, ..) = best.expect("there are tables left");
            let place = left.remove(at);
            is_fixed = false;
            done |= 1 << place;
            order.push(place);
        }
    }
    // The first table has about this many rows for the join, if all of them are needed.
    let first = &tables[order[0]];
    let is_table = matches!(parts[order[0]].input, Input::Table(_));
    let first_rows = (is_table && first.found == first.all).then_some(first.all as u64);
    Ok((order, first_rows))
}

/// Whether a table has something to do with those that are done, and how many of
/// its rows to expect for each of the rows so far.
fn add(
    parts: &[Part],
    tables: &[Estimate],
    terms: &[Term],
    done: Tables,
    place: usize,
) -> (bool, f64) {
    let bit = 1 << place;
    let (mut is_joined, mut share, mut columns) = (false, 1.0, Vec::new());
    for Term { expr, tables: used } in terms {
        if done == 0 || used & bit == 0 || used & !(done | bit) != 0 || used & done == 0 {
            continue;
        }
        let Expr::Compare(CompareOp::Eq, left, right) = expr else {
            share /= 3.0;
            continue;
        };
        is_joined = true;
        let mut different: f64 = 1.0;
        for side in [left, right] {
            if let Expr::Column(column) = **side {
                let owner = parts.partition_point(|part| part.columns.end <= column);
                let column = column - parts[owner].columns.start;
                if owner == place {
                    columns.push(column);
                }
                let all = tables[owner].all;
                different = different.max(match is_unique(&parts[owner], &[column]) {
                    true => all,
                    false => all.min(DIFFERENT),
                });
            }
        }
        share /= different;
    }
    let Estimate { all, found } = tables[place];
    if is_unique(&parts[place], &columns) {
        share = f64::min(share, 1.0 / all);
    }
    (is_joined, found * share)
}

/// Whether there can be only one row with certain values in these columns.
fn is_unique(part: &Part, columns: &[usize]) -> bool {
    let Input::Table(table) = &part.input else {
        return false;
    };
    let covers = |index: &Index| index.columns.iter().all(|column| columns.contains(column));
    let mut indexes = table.indexes.iter();
    indexes.any(|index| index.unique && index.is_usable() && covers(index))
}

/// Which share of a table's rows may meet all of these terms.
fn share<'e>(part: &Part, all: f64, terms: impl Iterator<Item = &'e Expr<usize>>) -> f64 {
    let different = all.min(DIFFERENT);
    let (mut share, mut count, mut columns) = (1.0, 1.0, Vec::new());
    for term in terms {
        share *= match term {
            Expr::Compare(CompareOp::Eq, left, right) => {
                for side in [left, right] {
                    if let Expr::Column(column) = **side {
                        columns.push(column - part.columns.start);
                    }
                }
                1.0 / different
            }
            Expr::In {
                operand,
                list,
                negated: false,
            } => {
                if let Expr::Column(column) = **operand {
                    columns.push(column - part.columns.start);
                    count *= list.len() as f64;
                }
                (list.len() as f64 / different).min(1.0)
            }
            Expr::IsNull { negated: false, .. } => 0.1,
            Expr::Between { negated: false, .. } => 0.1,
            _ => 1.0 / 3.0,
        };
    }
    match is_unique(part, &columns) {
        true => share.min(count / all),
        false => share,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::Row;
    use crate::sql::{self, ast::Command, ast::Statement};
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;
    use crate::value::Value;
    use crate::{Database, QueryResult};

    fn run(db: &mut Database, sql: &str) -> Result<Vec<Row>> {
        db.execute(sql).map(|result| match result {
            QueryResult::Rows { rows, .. } => rows,
            _ => Vec::new(),
        })
    }

    /// Joins the tables of a query in the order of the statement, and checks each
    /// condition where it is.
    fn join_slowly(db: &mut Database, sql: &str) -> Result<Vec<Row>> {
        let (command, _) = sql::parse(sql)?;
        let Command::Statement(Statement::Select(select)) = command else {
            panic!("{sql}");
        };
        let source = &mut Source {
            pager: &mut db.pager,
            changes: &db.changes,
            catalog: &db.catalog,
            is_sample: false,
        };
        let Bound { scope, parts, .. } = bind(source, select.tables)?;
        let filter = select.filter.map(|filter| {
            let resolve = |name: &_| scope.resolve(name);
            expr::bind(filter, &resolve).unwrap().0
        });
        let mut rows = vec![Row::new()];
        for part in parts {
            let Input::Table(table) = &part.input else {
                panic!("{sql}");
            };
            let condition = all(part.condition.into_iter().chain(part.filters).collect());
            let others = run(db, &format!("SELECT * FROM {}", table.name))?;
            let mut joined = Vec::new();
            for row in rows {
                let before = joined.len();
                for other in &others {
                    let both = [&row[..], other].concat();
                    let fits = condition.as_ref().map(|c| expr::truth(c, &both, &mut ()));
                    if fits.transpose()?.unwrap_or(Some(true)) == Some(true) {
                        joined.push(both);
                    }
                }
                if part.keep && joined.len() == before {
                    joined.push([row, vec![Value::Null; part.columns.len()]].concat());
                }
            }
            rows = joined;
        }
        if let Some(filter) = filter {
            let mut kept = Vec::new();
            for row in rows {
                if expr::truth(&filter, &row, &mut ())? == Some(true) {
                    kept.push(row);
                }
            }
            rows = kept;
        }
        Ok(rows)
    }

    /// A random condition about the first tables of a query.
    fn condition(random: &mut Random, tables: u64) -> String {
        let mut terms = Vec::new();
        for _ in 0..=random.below(3) {
            let [a, c] = [(); 2].map(|()| {
                let name = ["id", "a", "b"][random.below(3) as usize];
                format!("x{}.{name}", random.below(tables))
            });
            let (b, number) = (format!("x{}.a", tables - 1), random.below(8));
            terms.push(match random.below(12) {
                0..4 => format!("{b} = {a}"),
                4 => format!("{a} = {c}"),
                5 => format!("{a} < {c}"),
                6 => format!("{a} = {number}"),
                7 => format!("({a} = {b} OR {c} > {number})"),
                8 => format!("{a} + 1 = {c}"),
                9 => format!("{c} IS NULL"),
                10 => format!("12 / {a} > {c}"),
                _ => format!("{c} IN ({number}, {a})"),
            });
        }
        terms.join(" AND ")
    }

    #[test]
    fn joins_give_the_right_rows() {
        let (mut compared, mut rows, mut failed, mut divided) = (0, 0, 0, 0);
        for seed in 0..60 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
            let mut types = Vec::new();
            for table in 0..3 {
                let key = ["", " PRIMARY KEY"][random.below(2) as usize];
                let [a, b] = [(); 2]
                    .map(|()| ["INTEGER", "REAL", "DECIMAL(5, 1)"][random.below(3) as usize]);
                let sql = format!("CREATE TABLE t{table} (id INTEGER{key}, a {a}, b {b})");
                types.push([a, b]);
                db.execute(&sql).unwrap();
                for (number, columns) in ["a", "a, b", "b"].iter().enumerate() {
                    if random.below(3) == 0 {
                        let sql = format!("CREATE INDEX i{table}{number} ON t{table} ({columns})");
                        db.execute(&sql).unwrap();
                    }
                }
            }
            // Some of the rows are only in the transaction.
            for is_own in [false, true] {
                if is_own {
                    db.execute("BEGIN").unwrap();
                }
                for (table, types) in types.iter().enumerate() {
                    let most = [6, 30][random.below(2) as usize];
                    for id in 0..=random.below(most) {
                        let id = id + if is_own { 100 } else { 0 };
                        let mut value = || match random.below(9) {
                            8 => "NULL".into(),
                            value => value.to_string(),
                        };
                        let (a, b) = (value(), value());
                        // Half of a column of type REAL is between whole numbers.
                        let [a, b] =
                            [(a, types[0]), (b, types[1])].map(
                                |(value, data_type)| match data_type {
                                    "REAL" => format!("{value} + {id} % 2 / 2e0"),
                                    "DECIMAL(5, 1)" => format!("{value} + {id} % 2 / 2.0"),
                                    _ => value,
                                },
                            );
                        db.execute(&format!("INSERT INTO t{table} VALUES ({id}, {a}, {b})"))
                            .unwrap();
                    }
                }
            }
            db.execute("UPDATE t1 SET a = 3 WHERE b = 2").unwrap();
            db.execute("DELETE FROM t2 WHERE b = 1").unwrap();
            for _ in 0..40 {
                let count = 2 + random.below(2);
                let mut sql = format!("SELECT * FROM t{} x0", random.below(3));
                for number in 1..count {
                    let name = format!("t{} x{number}", random.below(3));
                    let condition = condition(&mut random, number + 1);
                    sql += &match random.below(6) {
                        0 if number == 1 => format!(", {name}"),
                        0..4 => format!(" JOIN {name} ON {condition}"),
                        _ => format!(" LEFT JOIN {name} ON {condition}"),
                    };
                }
                if random.below(2) == 0 {
                    sql += &format!(" WHERE {}", condition(&mut random, count));
                }
                let Ok(mut expected) = join_slowly(&mut db, &sql) else {
                    failed += 1;
                    continue;
                };
                let memory = [0, 300, 2000, 1 << 20][random.below(4) as usize];
                db.pager.set_memory(memory);
                let before = disk.temporary_blocks();
                let mut found = run(&mut db, &sql).unwrap_or_else(|e| panic!("{seed}, {sql}: {e}"));
                divided += u32::from(disk.temporary_blocks() > before);
                let sort = |rows: &mut Vec<Row>| rows.sort_by_key(|row| format!("{row:?}"));
                sort(&mut expected);
                sort(&mut found);
                assert!(
                    found == expected,
                    "{seed}, {memory}, {sql}:\n{found:?}\n{expected:?}"
                );
                compared += 1;
                rows += found.len();
            }
        }
        assert!(compared > 1500 && rows > 20_000 && failed > 50 && divided > 200);
    }

    /// Looking up rows has to end if it takes too long, whatever the reason is.
    #[test]
    fn looking_up_rows_ends_in_time() {
        let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
        db.execute_script(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER);
             CREATE TABLE u (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER);
             CREATE INDEX i ON u (a, b)",
        )
        .unwrap();
        for table in ["t", "u"] {
            let rows: Vec<_> = (0..5000).map(|i| format!("({i}, {i}, 1)")).collect();
            let sql = format!("INSERT INTO {table} VALUES {}", rows.join(", "));
            db.execute(&sql).unwrap();
        }
        let list: Vec<_> = (0..45).map(|i| i.to_string()).collect();
        let many = format!("u.b IN ({})", list.join(", "));
        db.execute("BEGIN").unwrap();
        // Each row, page and block is a step.
        for (condition, count, steps) in [
            ("u.a = t.a", 5000, 40_000),
            (&format!("u.a = t.a AND {many}"), 5000, 40_000),
            ("u.a = t.a AND u.b = 1", 1000, 40_000),
        ] {
            if count == 1000 {
                db.execute("DELETE FROM u WHERE id >= 1000").unwrap();
            }
            db.interrupter().interrupt_after(steps);
            let sql = format!("SELECT COUNT(u.id) FROM t LEFT JOIN u ON {condition}");
            let found = run(&mut db, &sql);
            db.interrupter().interrupt_after(0);
            let found = found.unwrap_or_else(|e| panic!("{condition}: {e}"));
            assert_eq!(found, [[Value::Integer(count)]], "{condition}");
        }
    }

    /// A subquery that doesn't depend on any other query runs once, also if it is
    /// in one that runs for each row. A prepared statement starts again each time.
    #[test]
    fn subqueries_keep_what_they_have_found() {
        let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
        db.execute("CREATE TABLE t (a INTEGER)").unwrap();
        let rows: Vec<_> = (0..300).map(|i| format!("({i})")).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
            .unwrap();
        let sql = "SELECT COUNT(*) FROM t WHERE EXISTS
            (SELECT 1 FROM (SELECT t.a AS b) u WHERE b IN (SELECT a FROM t v WHERE a > 9))";
        let prepared = crate::Prepared::new(sql).unwrap();
        for count in [290, 291] {
            db.interrupter().interrupt_after(10_000);
            let found = db.execute_with(&prepared, &[]);
            db.interrupter().interrupt_after(0);
            let Ok(QueryResult::Rows { rows, .. }) = found else {
                panic!("{found:?}");
            };
            assert_eq!(rows, [[Value::Integer(count)]]);
            db.execute("INSERT INTO t VALUES (500)").unwrap();
        }
    }
}
