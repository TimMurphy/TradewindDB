//! Queries in expressions.
//!
//! What such a query uses of the one around it becomes a parameter of it. For
//! each row, it is planned and run with the values of that row, so that it can
//! use indexes for them, unless it already has been run with the same values. A
//! query that doesn't use anything of the one around it only runs once.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use crate::catalog::Table;
use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::expr::{self, ExprType, Runner};
use crate::lookup;
use crate::number;
use crate::order;
use crate::prepared;
use crate::query::{self, Plan, Query, Row, Source};
use crate::runs;
use crate::scope::Scope;
use crate::sql::ast::{Expr, From, Item, Kind, Name, OrderBy, Select, Subquery};
use crate::time::{Date, Timestamp};
use crate::value::{DataType, Exact, Value};

/// A query in an expression, and what it has found so far.
pub struct Nested {
    pub select: Select,
    /// The types of its parameters.
    types: Vec<ExprType>,
    /// The type of its first column.
    pub data_type: ExprType,
    found: Mutex<Cache>,
    /// What [`prepare`] made of this, if it uses nothing of the queries around it.
    /// When one of those runs again, this doesn't have to.
    prepared: OnceLock<Arc<Nested>>,
}

/// What a query has found, by the values of its parameters.
#[derive(Default)]
struct Cache {
    found: HashMap<Row, Arc<Found>>,
    /// How much memory this takes up, about.
    used: usize,
}

enum Found {
    Value(Value),
    /// The values of all rows other than `NULL`, normalized, and whether there was
    /// one.
    Values(HashSet<Value>, bool),
}

impl Nested {
    /// Only parsed so far.
    pub fn new(select: Select) -> Nested {
        Nested {
            select,
            types: Vec::new(),
            data_type: None,
            found: Mutex::default(),
            prepared: OnceLock::new(),
        }
    }

    /// The query with values like those of its parameters.
    fn sample(&self) -> Result<Select> {
        let values: Vec<_> = self.types.iter().map(|t| sample(*t)).collect();
        prepared::insert_into_query(self.select.clone(), &values, &self.types)
    }

    /// Plans the query with such values.
    fn plan_sample(&self, source: &mut Source) -> Result<Query> {
        let select = self.sample()?;
        let is_sample = std::mem::replace(&mut source.is_sample, true);
        let query = query::plan(source, select);
        source.is_sample = is_sample;
        query
    }
}

impl std::fmt::Debug for Nested {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.select.fmt(f)
    }
}

impl PartialEq for Nested {
    fn eq(&self, other: &Nested) -> bool {
        self.select == other.select
    }
}

/// Some value of a type, for finding out how something is going to work.
pub fn sample(data_type: ExprType) -> Value {
    match data_type {
        Some(DataType::Text) => Value::Text(String::new()),
        Some(DataType::Blob) => Value::Blob([].into()),
        Some(DataType::Date) => Value::Date(Date::from_days(0).expect("it is in 1970")),
        Some(DataType::Timestamp) => Value::Timestamp(Timestamp::EPOCH),
        Some(DataType::Boolean) => Value::Boolean(false),
        Some(DataType::Integer) => Value::Integer(0),
        Some(DataType::Real) => Value::Real(0.0),
        Some(DataType::Decimal(_)) => Value::Decimal(Decimal::from_integer(0)),
        None => Value::Null,
    }
}

/// Whether there is a subquery in an expression.
pub fn has_subquery<C>(expr: &Expr<C>) -> bool {
    let mut found = matches!(expr, Expr::Subquery(_));
    expr.for_each_child(&mut |child| found = found || has_subquery(child));
    found
}

/// Checks the subqueries in an expression, and finds out what they use of the
/// query around them, whose columns are in `scope`. To be called before the names
/// in the expression are resolved.
pub fn prepare(source: &mut Source, expr: Expr, scope: &Scope) -> Result<Expr> {
    if !has_subquery(&expr) {
        return Ok(expr);
    }
    let Expr::Subquery(subquery) = expr else {
        return expr.map_children(&mut Ok, &mut |child| prepare(source, child, scope));
    };
    prepare_subquery(source, *subquery, scope).map(|subquery| Expr::Subquery(Box::new(subquery)))
}

fn prepare_subquery(source: &mut Source, subquery: Subquery, scope: &Scope) -> Result<Subquery> {
    let Subquery {
        kind,
        operand,
        query,
        ..
    } = subquery;
    let operand = match operand {
        Some(operand) => Some(prepare(source, operand, scope)?),
        None => None,
    };
    if let Some(prepared) = query.prepared.get() {
        return Ok(Subquery {
            kind,
            operand,
            as_real: false,
            query: prepared.clone(),
            outer: Vec::new(),
        });
    }
    let mut names: Vec<Name> = Vec::new();
    let select = capture(source, &mut Vec::new(), query.select.clone(), &mut |name| {
        if !scope.knows(&name) {
            return Expr::Column(name);
        }
        let place = names.iter().position(|other| *other == name);
        Expr::Parameter(place.unwrap_or_else(|| {
            names.push(name);
            names.len() - 1
        }))
    })?;
    let types = names.iter().map(|name| Ok(scope.resolve(name)?.1));
    let mut nested = Nested {
        types: types.collect::<Result<_>>()?,
        ..Nested::new(select)
    };
    let types = nested.plan_sample(source)?.types;
    if kind != Kind::Exists && types.len() != 1 {
        return Err(Error::Semantic(format!(
            "a subquery that is used as a value has to have one column, but this one has {}",
            types.len()
        )));
    }
    nested.data_type = types.first().copied().flatten();
    let nested = Arc::new(nested);
    if names.is_empty() {
        // It can't be there already, since this is the only thread.
        let _ = query.prepared.set(nested.clone());
    }
    Ok(Subquery {
        kind,
        operand,
        as_real: false,
        query: nested,
        outer: names.into_iter().map(Expr::Column).collect(),
    })
}

/// Replaces the names in a query that none of its own tables have by what `outer`
/// gives for them. `scopes` has the tables of the queries around this one, as far
/// as they are inside of the same subquery.
fn capture(
    source: &Source,
    scopes: &mut Vec<Scope>,
    select: Select,
    outer: &mut dyn FnMut(Name) -> Expr,
) -> Result<Select> {
    let mut select = select.map_queries(&mut |query, is_named| match is_named {
        true => Ok(query),
        false => capture(source, scopes, query, outer),
    })?;
    scopes.push(order::scope(source.catalog, &select.tables)?);
    // By itself, a name in these can also be one of the result.
    let names = select.items.iter().filter_map(|item| match item {
        Item::Expr(_, name) => Some(name.clone()),
        Item::All(_) => None,
    });
    let names: HashSet<String> = names.collect();
    let mut key = |expr: Expr| match expr {
        Expr::Column(Name {
            table: None,
            ref column,
        }) if names.contains(column) => Ok(expr),
        expr => Ok(match replace(source, scopes, expr, outer)? {
            // A number would mean a column of the result.
            Expr::Parameter(index) => Expr::Case {
                operand: None,
                branches: vec![(
                    Expr::Literal(Exact(Value::Boolean(true))),
                    Expr::Parameter(index),
                )],
                otherwise: None,
            },
            expr => expr,
        }),
    };
    let mut order = Vec::new();
    for OrderBy { expr, descending } in std::mem::take(&mut select.order) {
        let expr = key(expr)?;
        // Values of the other query don't change the order.
        if !matches!(expr, Expr::Case { operand: None, ref branches, .. }
            if matches!(branches[..], [(Expr::Literal(_), Expr::Parameter(_))]))
        {
            order.push(OrderBy { expr, descending });
        }
    }
    let group = std::mem::take(&mut select.group).into_iter().map(key);
    let group = group.collect::<Result<_>>()?;
    let mut select = select.map(&mut |expr| replace(source, scopes, expr, outer))?;
    (select.order, select.group) = (order, group);
    scopes.pop();
    Ok(select)
}

/// The rare cases have functions of their own, which keeps this one small: it is
/// on the stack once for each level of an expression.
fn replace(
    source: &Source,
    scopes: &mut Vec<Scope>,
    expr: Expr,
    outer: &mut dyn FnMut(Name) -> Expr,
) -> Result<Expr> {
    match expr {
        Expr::Column(name) => Ok(match scopes.iter().any(|scope| scope.knows(&name)) {
            true => Expr::Column(name),
            false => outer(name),
        }),
        Expr::Subquery(subquery) => replace_in_subquery(source, scopes, subquery, outer),
        expr => {
            let expr =
                expr.map_children(&mut Ok, &mut |child| replace(source, scopes, child, outer))?;
            check_aggregate(&expr)?;
            Ok(expr)
        }
    }
}

fn replace_in_subquery(
    source: &Source,
    scopes: &mut Vec<Scope>,
    mut subquery: Box<Subquery>,
    outer: &mut dyn FnMut(Name) -> Expr,
) -> Result<Expr> {
    let mut is_same = true;
    let select = subquery.query.select.clone();
    let select = capture(source, scopes, select, &mut |name| {
        let replaced = outer(name);
        is_same = is_same && matches!(replaced, Expr::Column(_));
        replaced
    })?;
    if !is_same {
        subquery.query = Arc::new(Nested::new(select));
    }
    subquery.operand = match subquery.operand {
        Some(operand) => Some(replace(source, scopes, operand, outer)?),
        None => None,
    };
    Ok(Expr::Subquery(subquery))
}

/// In standard SQL, such an aggregate would belong to the query around it.
fn check_aggregate(expr: &Expr) -> Result<()> {
    if let Expr::Aggregate(aggregate) = expr
        && let Some(operand) = &aggregate.operand
        && uses(operand) == (true, false)
    {
        return Err(Error::Semantic(format!(
            "{} in a subquery can't only be about columns of the query around it",
            aggregate.function.name()
        )));
    }
    Ok(())
}

/// Whether an expression has parameters, and whether it has columns.
fn uses(expr: &Expr) -> (bool, bool) {
    let mut found = match expr {
        Expr::Parameter(_) => (true, false),
        Expr::Column(_) | Expr::Subquery(_) => (false, true),
        _ => (false, false),
    };
    expr.for_each_child(&mut |child| {
        let (parameters, columns) = uses(child);
        found = (found.0 || parameters, found.1 || columns);
    });
    found
}

impl Runner for Source<'_> {
    fn run(&mut self, subquery: &Subquery<usize>, row: &[Value]) -> Result<Value> {
        let mut values = Row::with_capacity(subquery.outer.len());
        for expr in &subquery.outer {
            values.push(expr::evaluate(expr, row, self)?);
        }
        let operand = match &subquery.operand {
            Some(operand) => Some(expr::evaluate(operand, row, self)?),
            None => None,
        };
        let found = find(self, subquery, values)?;
        Ok(match (&*found, operand) {
            (Found::Value(value), _) => value.clone(),
            // Without any row, not even NULL could be among them.
            (Found::Values(values, false), _) if values.is_empty() => Value::Boolean(false),
            (Found::Values(..), None | Some(Value::Null)) => Value::Null,
            (Found::Values(values, has_null), Some(operand)) => {
                match (values.contains(&*number::normalize(&operand)), has_null) {
                    (false, true) => Value::Null,
                    (found, _) => Value::Boolean(found),
                }
            }
        })
    }
}

/// What a subquery gives with these values for its parameters.
fn find(source: &mut Source, subquery: &Subquery<usize>, mut values: Row) -> Result<Arc<Found>> {
    // Equal decimals can be written differently, and then give different texts. No
    // parameter uses what comes after the values.
    let scales = values.iter().filter_map(|value| match value {
        Value::Decimal(decimal) => Some(Value::Integer(decimal.scale().into())),
        _ => None,
    });
    values.extend(scales.collect::<Vec<_>>());
    // A query never contains itself, so this can't be locked already. Nothing can
    // go wrong in the cache when there is a panic.
    let cache = subquery.query.found.lock();
    let mut cache = cache.unwrap_or_else(PoisonError::into_inner);
    if let Some(found) = cache.found.get(&values) {
        return Ok(found.clone());
    }
    source.pager.interrupter().check()?;
    let Nested { select, types, .. } = &*subquery.query;
    let select = prepared::insert_into_query(select.clone(), &values, types)?;
    let mut step = query::plan(source, select)?.step;
    let mut used = runs::size(&values);
    let found = match subquery.kind {
        Kind::Exists => Found::Value(Value::Boolean(step.next(source)?.is_some())),
        Kind::Value => {
            let first = step.next(source)?;
            if first.is_some() && step.next(source)?.is_some() {
                return Err(Error::Semantic(
                    "a subquery that is used as a value has more than one row".into(),
                ));
            }
            let value = first.and_then(|mut row| row.pop()).unwrap_or(Value::Null);
            used += runs::size(std::slice::from_ref(&value));
            Found::Value(value)
        }
        Kind::In => {
            let (mut found, mut has_null) = (HashSet::new(), false);
            while let Some(mut row) = step.next(source)? {
                match row.pop() {
                    None | Some(Value::Null) => has_null = true,
                    Some(mut value) => {
                        if subquery.as_real {
                            value = number::widen(value, DataType::Real)?;
                        }
                        let value = number::normalize(&value).into_owned();
                        let size = runs::size(std::slice::from_ref(&value));
                        if found.insert(value) {
                            used += size;
                        }
                    }
                }
            }
            Found::Values(found, has_null)
        }
    };
    if cache.used + used > source.pager.memory() {
        *cache = Cache::default();
    }
    let found = Arc::new(found);
    cache.used += used;
    cache.found.insert(values, found.clone());
    Ok(found)
}

/// How many values of an `IN` to look up in an index, at most.
const MOST_VALUES: usize = 1000;

/// Replaces subqueries that don't depend on the row by their values, so that an
/// index can be used for these, but only in terms for which one may help. Without
/// `source`, they get some value, which only shows whether that is possible.
pub fn insert_values(
    table: &Table,
    condition: Expr<usize>,
    source: &mut Option<&mut Source>,
) -> Result<Expr<usize>> {
    if let Expr::And(terms) = condition {
        let terms = terms.into_iter();
        let terms = terms.map(|term| insert_values(table, term, source));
        return terms.collect::<Result<_>>().map(Expr::And);
    }
    // Together with other terms, these can help even if they don't by themselves.
    let is_simple = match &condition {
        Expr::Subquery(subquery) => subquery.kind == Kind::In,
        Expr::Compare(..) | Expr::In { .. } | Expr::Between { .. } => true,
        _ => false,
    };
    if is_simple || lookup::find(table, &insert_all(condition.clone(), &mut None)?).is_some() {
        insert_all(condition, source)
    } else {
        Ok(condition)
    }
}

fn insert_all(expr: Expr<usize>, source: &mut Option<&mut Source>) -> Result<Expr<usize>> {
    match expr {
        Expr::Subquery(subquery) if subquery.outer.is_empty() => insert_value(subquery, source),
        expr => expr.map_children(&mut Ok, &mut |child| insert_all(child, source)),
    }
}

fn insert_value(
    mut subquery: Box<Subquery<usize>>,
    source: &mut Option<&mut Source>,
) -> Result<Expr<usize>> {
    let found = match source {
        Some(source) => match find(source, &subquery, Row::new()) {
            // Maybe no row needs it. If one does, this comes up again.
            Err(Error::Semantic(_) | Error::Arithmetic(_) | Error::Type(_)) => {
                return Ok(Expr::Subquery(subquery));
            }
            found => found?,
        },
        None => {
            let data_type = subquery.query.data_type.or(Some(DataType::Integer));
            Arc::new(Found::Value(sample(data_type)))
        }
    };
    let list = match (&*found, subquery.kind) {
        (Found::Value(value), Kind::Value | Kind::Exists) => {
            return Ok(Expr::Literal(Exact(value.clone())));
        }
        (Found::Value(value), Kind::In) => vec![Expr::Literal(Exact(value.clone()))],
        (Found::Values(values, _), _) if values.len() > MOST_VALUES => {
            return Ok(Expr::Subquery(subquery));
        }
        (Found::Values(values, has_null), _) => {
            let values = values
                .iter()
                .cloned()
                .chain(has_null.then_some(Value::Null));
            values.map(|value| Expr::Literal(Exact(value))).collect()
        }
    };
    Ok(match subquery.operand.take() {
        Some(operand) if !list.is_empty() => Expr::In {
            operand: Box::new(operand),
            list,
            negated: false,
        },
        _ => Expr::Literal(Exact(Value::Boolean(false))),
    })
}

/// Shows how the subqueries of expressions work.
pub fn explain<'e>(
    exprs: impl IntoIterator<Item = &'e Expr<usize>>,
    source: &mut Source,
    plan: &mut Plan,
) -> Result<()> {
    fn collect<'e>(expr: &'e Expr<usize>, found: &mut Vec<&'e Subquery<usize>>) {
        if let Expr::Subquery(subquery) = expr {
            found.push(subquery);
        }
        expr.for_each_child(&mut |child| collect(child, found));
    }
    let mut found = Vec::new();
    for expr in exprs {
        collect(expr, &mut found);
    }
    for subquery in found {
        plan.branch(|plan| {
            plan.add(match subquery.outer.is_empty() {
                true => "run a subquery once",
                false => "run a subquery for each row with other values",
            });
            let query = subquery.query.plan_sample(source)?;
            query.step.explain(source, plan)
        })?;
    }
    Ok(())
}

/// About how many rows a query has. This is hardly more than a guess.
pub fn estimate_rows(source: &mut Source, select: &Select) -> Result<f64> {
    let mut rows: f64 = 1.0;
    for joined in &select.tables {
        let size = match &joined.table {
            From::Table(table) => {
                let table = source.catalog.table(table)?;
                crate::changes::estimate_rows(source, table)? as f64
            }
            From::Listed(listed) => {
                let table = source.catalog.listed(listed)?;
                crate::changes::estimate_rows(source, table)? as f64
            }
            From::Query(query) => estimate_rows(source, query)?,
            From::Combined(_, queries) => {
                let mut sum = 0.0;
                for query in queries {
                    sum += estimate_rows(source, query)?;
                }
                sum
            }
        };
        rows = rows.max(size);
    }
    if select.filter.is_some() {
        rows /= 3.0;
    }
    if !select.group.is_empty() || select.distinct {
        rows /= 10.0;
    }
    if let Some(Expr::Literal(Exact(Value::Integer(limit)))) = select.limit {
        rows = rows.min(limit as f64);
    }
    Ok(rows.max(1.0))
}
