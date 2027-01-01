//! Runs queries.
//!
//! A query is a chain of steps. Each asks the one before it for a row whenever
//! it needs one, so no more rows are read than necessary, and only those steps
//! that need many rows at once keep them in memory.

use std::borrow::Borrow;
use std::ops::ControlFlow;
use std::sync::Arc;

use crate::catalog::{Catalog, Index, Table};
use crate::changes::{self, Changes, Columns, Decoder, RowId, Scan, TableId};
use crate::error::{Error, Result};
use crate::expr::{self, ExprType};
use crate::group::{Distinct, Groups};
use crate::join::Input;
use crate::lookup::{self, Lookup, Ordered};
use crate::nested;
use crate::number;
use crate::order::{self, Part};
use crate::parallel;
use crate::runs::{Queue, SortKey, Sorted, Sorter};
use crate::scope::Scope;
use crate::sql::ast::{Aggregate, Expr, Item, Name, OrderBy, Select, Summary};
use crate::storage::btree;
use crate::storage::large::Piece;
use crate::storage::pager::{PageNo, Pager};
use crate::value::{DataType, Exact, Value};

/// What a query reads from.
pub struct Source<'a> {
    pub pager: &'a mut Pager,
    pub changes: &'a Changes,
    pub catalog: &'a Catalog,
    /// Whether a query is only planned with some values for its parameters, which
    /// may not make sense in `LIMIT` and `OFFSET`.
    pub is_sample: bool,
}

pub type Row = Vec<Value>;

/// Steps borrow nothing, so that a query can be kept between rows.
pub trait Step: Send + Sync {
    /// The next row, or `None` if there are no more.
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>>;

    /// Puts the next row into `row`, in place of what that had, and returns whether there
    /// was one. A step that can use the memory of `row` again does that here, which takes
    /// less time for whoever doesn't keep the rows.
    fn next_into(&mut self, source: &mut Source, row: &mut Row) -> Result<bool> {
        Ok(match self.next(source)? {
            Some(next) => {
                *row = next;
                true
            }
            None => false,
        })
    }

    /// Adds rows to groups in a way that takes less time than handing them over one by
    /// one, if there is one. That can be all rows or only some. The others are still to be
    /// read.
    fn summarize(&mut self, _source: &mut Source, _groups: &mut Groups) -> Result<()> {
        Ok(())
    }

    /// Says how this is going to work. To be called before the first row.
    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()>;
}

/// How a statement is going to work, for people: one line for each step, and
/// under it, further to the right, where that gets its rows from.
#[derive(Default)]
pub struct Plan {
    pub lines: Vec<String>,
    depth: usize,
}

impl Plan {
    pub fn add(&mut self, line: impl std::fmt::Display) {
        let indent = "  ".repeat(self.depth);
        self.lines.push(format!("{indent}{line}"));
        self.depth += 1;
    }

    /// Adds one of several steps that give rows to the last one.
    pub fn branch(&mut self, add: impl FnOnce(&mut Plan) -> Result<()>) -> Result<()> {
        let depth = self.depth;
        let result = add(self);
        self.depth = depth;
        result
    }
}

pub struct Query {
    /// The names of the result's columns.
    pub columns: Vec<String>,
    pub types: Vec<ExprType>,
    pub step: Box<dyn Step>,
}

/// Checks a query against the catalog, and decides how to run it.
pub fn plan(source: &mut Source, mut select: Select) -> Result<Query> {
    let tables = std::mem::take(&mut select.tables);
    let mut bound = order::bind(source, tables)?;
    let scope = std::mem::take(&mut bound.scope);
    let select = select.map(&mut |expr| nested::prepare(source, expr, &scope))?;
    let resolve = |name: &Name| scope.resolve(name);
    // With only one table, more can be done while it is read.
    let table = match &bound.parts[..] {
        [
            Part {
                input: Input::Table(table),
                ..
            },
        ] => Some(table.clone()),
        _ => None,
    };

    let (mut columns, mut exprs, mut types) = (Vec::new(), Vec::new(), Vec::new());
    for item in select.items {
        match item {
            Item::All(table) => {
                for (place, name) in scope.all(table.as_deref())? {
                    exprs.push(Expr::Column(place));
                    types.push(scope.data_type(place));
                    columns.push(name.to_string());
                }
            }
            Item::Expr(expr, name) => {
                let (expr, data_type) = expr::bind_with_aggregates(expr, &resolve)?;
                exprs.push(expr);
                types.push(data_type);
                columns.push(name);
            }
        }
    }

    let filter = select.filter;
    let filter = filter.map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &resolve));
    let mut filter = filter
        .transpose()?
        .map(|filter| bound.place(filter))
        .transpose()?;
    if table.is_some() {
        let mut terms = bound.take_filters();
        bound.parts.clear();
        terms.extend(filter);
        filter = order::all(terms);
    }
    let filter = filter.map(order::cheap_first);
    let width = exprs.len();
    let order = plan_order(
        select.order,
        select.distinct,
        &columns,
        &mut exprs,
        &resolve,
    )?;
    let limit = plan_count(source, select.limit, "LIMIT")?;
    let offset = plan_count(source, select.offset, "OFFSET")?.unwrap_or(0);
    // No row after these can be in the result.
    let keep = limit.map(|limit| limit.saturating_add(offset));
    let keys = plan_keys(select.group, &columns, &exprs, &scope)?;
    let group_filter = match select.group_filter {
        Some(filter) => {
            let (filter, data_type) = expr::bind_with_aggregates(filter, &resolve)?;
            expr::check_type(data_type, DataType::Boolean, "HAVING")?;
            Some(filter)
        }
        None => None,
    };
    let has_groups = !keys.is_empty()
        || group_filter.is_some()
        || exprs
            .iter()
            .any(|expr| expr::find_aggregate(expr).is_some());
    if !has_groups {
        let placed = exprs.into_iter().map(|expr| bound.place(expr));
        exprs = placed.collect::<Result<_>>()?;
    }
    let mut read = table.map(|table| {
        let used = vec![false; bound.types.len()].into();
        Read::new(&table, filter.clone(), used)
    });
    if let Some(read) = &mut read
        && let Some(keep) = keep
        && !has_groups
        && !select.distinct
    {
        let order = order.iter().map(|&(place, descending)| {
            let column = column_of(&exprs[place])?;
            Some((column, descending))
        });
        if let Some(order) = order.collect::<Option<Vec<_>>>()
            && !order.is_empty()
        {
            read.only_first(&[order], keep, false);
        }
    }
    // The columns whose values are needed for more than the condition.
    let mut used = vec![false; bound.types.len()];
    let mut groups = None;
    if !has_groups {
        exprs
            .iter()
            .for_each(|expr| expr::add_columns(expr, &mut used));
    } else {
        // From here on, expressions use the columns of the groups.
        let names = |index: usize| scope.name(index);
        let mut aggregates = Vec::new();
        let mut regrouped = Vec::with_capacity(exprs.len());
        for expr in exprs {
            regrouped.push(regroup(expr, &keys, &mut aggregates, &names)?);
        }
        exprs = regrouped;
        let filter = group_filter
            .map(|filter| regroup(filter, &keys, &mut aggregates, &names))
            .transpose()?;
        let keys = keys.into_iter().map(|key| bound.place(key));
        let keys: Vec<_> = keys.collect::<Result<_>>()?;
        for aggregate in &mut aggregates {
            let operand = aggregate.operand.take().map(|operand| bound.place(operand));
            aggregate.operand = operand.transpose()?;
        }
        // The smallest and largest values are at the ends of an index.
        let ends = aggregates.iter().map(|aggregate| {
            let descending = match aggregate.function {
                Summary::Min => false,
                Summary::Max => true,
                Summary::Avg | Summary::Count | Summary::Sum => return None,
            };
            Some(vec![(column_of(aggregate.operand.as_ref()?)?, descending)])
        });
        if let Some(read) = &mut read
            && keys.is_empty()
            && let Some(ends) = ends.collect::<Option<Vec<_>>>()
        {
            read.only_first(&ends, 1, true);
        }
        let operands = aggregates.iter().filter_map(|a| a.operand.as_ref());
        for expr in keys.iter().chain(operands) {
            expr::add_columns(expr, &mut used);
        }
        groups = Some((Groups::new(keys, aggregates), filter));
    }

    let mut step: Box<dyn Step> = match read {
        Some(mut read) => {
            read.set_used(used.into());
            Box::new(read)
        }
        None if bound.parts.is_empty() => Box::new(Once {
            filter,
            done: false,
        }),
        None => order::join(source, bound.parts, filter, used, &bound.types)?,
    };
    if let Some((groups, filter)) = groups {
        step = Box::new(Group {
            input: Some(step),
            groups,
        });
        if let Some(filter) = filter {
            step = Box::new(Filter {
                input: step,
                filter,
                what: "groups that meet HAVING",
            });
        }
    }

    // Often the result is just the rows as they are read.
    let mut places = exprs.iter().enumerate();
    let is_same = !has_groups
        && exprs.len() == bound.types.len()
        && places.all(|(place, expr)| matches!(expr, Expr::Column(index) if *index == place));
    let has_more = exprs.len() > width;
    let mut step = match is_same {
        true => step,
        false => Box::new(Calculate { input: step, exprs }),
    };
    if select.distinct {
        step = Box::new(Unique {
            input: Some(step),
            rows: Distinct::default(),
        });
    }
    if !order.is_empty() {
        step = Box::new(Sort::Unsorted(step, Sorter::new(order, keep)));
    }
    if limit.is_some() || offset > 0 {
        step = Box::new(Limit {
            input: step,
            offset,
            left: limit,
        });
    }
    if has_more {
        step = Box::new(Shorten { input: step, width });
    }
    Ok(Query {
        columns,
        types,
        step,
    })
}

/// The column that an expression consists of, if it is one.
fn column_of(expr: &Expr<usize>) -> Option<usize> {
    match expr {
        Expr::Column(column) => Some(*column),
        _ => None,
    }
}

/// The column of the result that a number in `clause` stands for.
fn place_of_number(number: i64, width: usize, clause: &str) -> Result<usize> {
    let place = usize::try_from(number).ok().and_then(|n| n.checked_sub(1));
    place
        .filter(|&place| place < width)
        .ok_or_else(|| Error::Semantic(format!("the result has no column {number} for {clause}")))
}

/// The column of the result that a name in `clause` stands for, if there is one.
fn place_of_name(
    name: &str,
    columns: &[String],
    exprs: &[Expr<usize>],
    clause: &str,
) -> Result<Option<usize>> {
    let has_name = |place: &usize| columns[*place].eq_ignore_ascii_case(name);
    let mut places = (0..columns.len()).filter(has_name);
    let place = places.next();
    if place.is_some_and(|first| places.any(|other| exprs[other] != exprs[first])) {
        return Err(Error::Semantic(format!(
            "'{name}' in {clause} could be any of several columns of the result"
        )));
    }
    Ok(place)
}

/// Finds out what to group by. A name means a column of the table first, unlike
/// in `ORDER BY`, as in PostgreSQL.
fn plan_keys(
    group: Vec<Expr>,
    columns: &[String],
    exprs: &[Expr<usize>],
    scope: &Scope,
) -> Result<Vec<Expr<usize>>> {
    let mut keys = Vec::with_capacity(group.len());
    for expr in group {
        let place = match &expr {
            Expr::Literal(Exact(Value::Integer(number))) => {
                Some(place_of_number(*number, columns.len(), "GROUP BY")?)
            }
            Expr::Column(Name {
                table: None,
                column,
            }) if !scope.has_column(column) => place_of_name(column, columns, exprs, "GROUP BY")?,
            _ => None,
        };
        let key = match place {
            Some(place) if expr::find_aggregate(&exprs[place]).is_some() => {
                return Err(Error::Semantic(format!(
                    "GROUP BY can't use '{}', which is calculated from the groups",
                    columns[place]
                )));
            }
            Some(place) => exprs[place].clone(),
            None => expr::bind(expr, &|name| scope.resolve(name))?.0,
        };
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    Ok(keys)
}

/// Makes an expression use the columns of the groups, which are the keys and
/// then the aggregates, instead of those of the table. Adds the aggregates that
/// it needs.
fn regroup(
    expr: Expr<usize>,
    keys: &[Expr<usize>],
    aggregates: &mut Vec<Aggregate<usize>>,
    names: &dyn Fn(usize) -> String,
) -> Result<Expr<usize>> {
    if let Some(place) = keys.iter().position(|key| *key == expr) {
        return Ok(Expr::Column(place));
    }
    if let Expr::Aggregate(aggregate) = expr {
        let place = aggregates.iter().position(|other| *other == *aggregate);
        let place = place.unwrap_or_else(|| {
            aggregates.push(*aggregate);
            aggregates.len() - 1
        });
        return Ok(Expr::Column(keys.len() + place));
    }
    if let Some((length, place)) = leading_key(&expr, keys) {
        let mut regroup = |operand| regroup(operand, keys, aggregates, names);
        return regroup_rest(expr, length, Expr::Column(place), &mut regroup);
    }
    expr.map_children(
        &mut |index| {
            Err(Error::Semantic(format!(
                "'{}' has to be in GROUP BY or in an aggregate",
                names(index)
            )))
        },
        &mut |operand| regroup(operand, keys, aggregates, names),
    )
}

/// The longest key that a chain of terms starts with, as `a + b + 1` does with
/// `a + b`: how many terms the key has after the first one, and its place.
fn leading_key(expr: &Expr<usize>, keys: &[Expr<usize>]) -> Option<(usize, usize)> {
    let lengths = keys.iter().enumerate().filter_map(|(place, key)| {
        let length = match (expr, key) {
            (Expr::Calculate(first, rest), Expr::Calculate(key_first, key_rest)) => {
                (first == key_first && rest.starts_with(key_rest)).then_some(key_rest.len())
            }
            (Expr::And(terms), Expr::And(key)) | (Expr::Or(terms), Expr::Or(key)) => {
                terms.starts_with(key).then_some(key.len() - 1)
            }
            _ => None,
        };
        Some((length?, place))
    });
    lengths.max()
}

/// Puts `key` in the place of a chain's first term and the next `length`.
fn regroup_rest(
    expr: Expr<usize>,
    length: usize,
    key: Expr<usize>,
    regroup: &mut dyn FnMut(Expr<usize>) -> Result<Expr<usize>>,
) -> Result<Expr<usize>> {
    let mut regroup_terms = |terms: Vec<Expr<usize>>| {
        let rest = terms.into_iter().skip(length + 1).map(&mut *regroup);
        std::iter::once(Ok(key.clone()))
            .chain(rest)
            .collect::<Result<Vec<_>>>()
    };
    match expr {
        Expr::And(terms) => regroup_terms(terms).map(Expr::And),
        Expr::Or(terms) => regroup_terms(terms).map(Expr::Or),
        Expr::Calculate(_, rest) => {
            let rest = rest.into_iter().skip(length);
            let rest = rest.map(|(operator, operand)| Ok((operator, regroup(operand)?)));
            Ok(Expr::Calculate(Box::new(key), rest.collect::<Result<_>>()?))
        }
        _ => unreachable!("only chains start with a key"),
    }
}

/// Finds out which columns to sort by. What isn't in the result is added to
/// `exprs`, which starts with the result's expressions.
fn plan_order(
    order: Vec<OrderBy>,
    distinct: bool,
    columns: &[String],
    exprs: &mut Vec<Expr<usize>>,
    resolve: &expr::Resolve,
) -> Result<Vec<SortKey>> {
    let mut keys = Vec::with_capacity(order.len());
    for OrderBy { expr, descending } in order {
        // A number or a name by itself means a column of the result first.
        let place = match &expr {
            Expr::Literal(Exact(Value::Integer(number))) => {
                Some(place_of_number(*number, columns.len(), "ORDER BY")?)
            }
            Expr::Column(Name {
                table: None,
                column,
            }) => place_of_name(column, columns, exprs, "ORDER BY")?,
            _ => None,
        };
        let place = match place {
            Some(place) => place,
            None => {
                let expr = expr::bind_with_aggregates(expr, resolve)?.0;
                let found = exprs.iter().position(|other| *other == expr);
                if distinct && found.is_none() {
                    return Err(Error::Semantic(
                        "with DISTINCT, ORDER BY can only use what is in the result".into(),
                    ));
                }
                found.unwrap_or_else(|| {
                    exprs.push(expr);
                    exprs.len() - 1
                })
            }
        };
        keys.push((place, descending));
    }
    Ok(keys)
}

/// Evaluates what follows `LIMIT` or `OFFSET`. `None` is for no limit.
fn plan_count(source: &mut Source, count: Option<Expr>, user: &str) -> Result<Option<u64>> {
    let Some(count) = count else {
        return Ok(None);
    };
    let no_columns = |name: &Name| {
        Err(Error::Semantic(format!(
            "{user} can't depend on a column, but found '{name}'"
        )))
    };
    let count = expr::bind_as(count, DataType::Integer, user, &no_columns)?;
    if source.is_sample && !matches!(count, Expr::Literal(_)) {
        return Ok(None);
    }
    match expr::evaluate(&count, &[], source)? {
        Value::Integer(count) => match u64::try_from(count) {
            Ok(count) => Ok(Some(count)),
            Err(_) if source.is_sample => Ok(None),
            Err(_) => Err(Error::Semantic(format!("{user} can't be negative"))),
        },
        _ => Ok(None),
    }
}

/// A single row without columns, if the condition is true.
struct Once {
    filter: Option<Expr<usize>>,
    done: bool,
}

impl Step for Once {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        let first = !std::mem::replace(&mut self.done, true);
        Ok((first && meets(&self.filter, &[], source)?).then(Row::new))
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        plan.add(format_args!("calculate one row{}", check(&self.filter)));
        nested::explain(&self.filter, source, plan)
    }
}

/// Reads the rows of a table that meet a condition. Reads only some of the
/// others if an index helps.
pub struct Read {
    scan: Scan,
    table: Arc<Table>,
    filter: Option<Arc<Expr<usize>>>,
    /// Whether each column is needed for more than the filter.
    used: Arc<[bool]>,
    /// Whether the rows are also needed as they are encoded.
    keeps_encoded: bool,
    /// Whether the indexes depend on the values of subqueries. Until they have
    /// run, `scan` is only an example of how the indexes are used.
    is_sample: bool,
    /// If this isn't empty, only the first rows in each of these orders are
    /// needed. They have to be sorted after this, because the rows that the
    /// transaction has changed come last.
    ends: Vec<Ordered>,
    /// How many that are.
    keep: u64,
    /// The rows that have been found in this way.
    first: Queue,
}

impl Read {
    /// Reads the rows that meet `filter`. Columns that neither that nor `used`
    /// have are `NULL`.
    pub fn new(table: &Arc<Table>, filter: Option<Expr<usize>>, used: Arc<[bool]>) -> Read {
        Read::filtered(table, filter.map(Arc::new), used)
    }

    pub fn filtered(
        table: &Arc<Table>,
        filter: Option<Arc<Expr<usize>>>,
        used: Arc<[bool]>,
    ) -> Read {
        let find = |filter: &_| lookup::find(table, filter);
        let lookups = filter.as_deref().and_then(find);
        if let Some(condition) = filter.as_deref()
            && nested::has_subquery(condition)
            && let Ok(condition) = nested::insert_values(table, condition.clone(), &mut None)
            && let samples = find(&condition)
            && samples != lookups
        {
            return Read {
                is_sample: true,
                ..Read::with_lookups(table, filter, used, samples)
            };
        }
        Read::with_lookups(table, filter, used, lookups)
    }

    /// Reads the rows that these indexes lead to, or all without them.
    pub fn with_lookups(
        table: &Arc<Table>,
        filter: Option<Arc<Expr<usize>>>,
        used: Arc<[bool]>,
        lookups: Option<Vec<Lookup>>,
    ) -> Read {
        Read {
            scan: Scan::new(table, columns(filter.as_deref(), &used), lookups),
            table: table.clone(),
            filter,
            used,
            keeps_encoded: false,
            is_sample: false,
            ends: Vec::new(),
            keep: 0,
            first: Queue::default(),
        }
    }

    /// Says which columns are needed for more than the filter. To be called before
    /// the first row.
    fn set_used(&mut self, used: Arc<[bool]>) {
        self.scan
            .set_columns(columns(self.filter.as_deref(), &used));
        self.used = used;
    }

    /// Lets this leave out rows other than the first ones in each of these
    /// orders, if indexes help with that. Some can be there more than once. With
    /// `not_null`, rows don't count if they have `NULL` in the column that the
    /// order is about.
    fn only_first(&mut self, orders: &[Vec<SortKey>], keep: u64, not_null: bool) {
        if self.is_sample {
            return;
        }
        let filter = self.filter.as_deref();
        let ends = orders
            .iter()
            .map(|order| lookup::in_order(&self.table, filter, order, not_null));
        if let Some(ends) = ends.collect::<Option<_>>() {
            self.ends = ends;
            self.keep = keep;
        }
    }

    /// How many entries of an index to look at before reading the whole table.
    /// Going to a row through an index takes less time than reading a page of the
    /// table and its rows.
    fn most_entries(&self, source: &mut Source) -> Result<u64> {
        let TableId::Stored(_) = self.table.id else {
            return Ok(0);
        };
        let mut pages = btree::estimate_leaves::<u64>(source.pager, self.table.root)?;
        let mut columns = self.table.columns.iter().zip(&*self.used);
        if self.table.values != 0
            && columns.any(|(column, used)| {
                *used && matches!(column.data_type, DataType::Text | DataType::Blob)
            })
        {
            // All of these may have to be read for the whole table.
            pages += btree::estimate_leaves::<Piece>(source.pager, self.table.values)?;
        }
        Ok(100 + pages / 2)
    }

    /// Finds these first rows, without those that the transaction has changed.
    /// Gives up if that could take longer than reading the whole table, because
    /// few rows meet the condition.
    fn find_first(&self, source: &mut Source, ends: &[Ordered]) -> Result<Option<Queue>> {
        let mut found = First {
            read: self,
            changes: source.changes,
            catalog: source.catalog,
            is_sample: source.is_sample,
            count: 0,
            rows: Queue::default(),
        };
        let most = self.most_entries(source)?;
        if self.keep > most {
            return Ok(None);
        }
        for end in ends {
            found.count = 0;
            let columns = columns(self.filter.as_deref(), &self.used);
            let done = changes::read_in_order(
                source.pager,
                source.changes,
                &self.table,
                columns,
                end,
                most,
                &mut found,
            )?;
            if !done {
                return Ok(None);
            }
        }
        found.rows.finish(source.pager)?;
        Ok(Some(found.rows))
    }

    pub fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        let (table, check) = (&self.table.name, check(&self.filter));
        let index_name = |index: &Index| match &index.name {
            Some(name) => format!("index '{name}'"),
            None => {
                let columns = index.columns.iter();
                let columns = columns.map(|&column| &self.table.columns[column].name[..]);
                format!("the key ({})", columns.collect::<Vec<_>>().join(", "))
            }
        };
        let whole = match self.scan.lookups() {
            None => format!("read all of table '{table}'{check}"),
            Some([]) => {
                format!("read nothing of table '{table}', because no row can meet the condition")
            }
            Some(lookups) => {
                let lookups = lookups.iter().map(|lookup| {
                    let count = lookup.ranges.len();
                    let plural = if count == 1 { "" } else { "s" };
                    format!("{count} part{plural} of {}", index_name(&lookup.index))
                });
                let lookups = lookups.collect::<Vec<_>>().join(" and ");
                format!("find rows of table '{table}' through {lookups}{check}")
            }
        };
        if self.ends.is_empty() || self.keep > self.most_entries(source)? {
            plan.add(whole);
            return nested::explain(self.filter.as_deref(), source, plan);
        }
        let ends = self.ends.iter().map(|end| {
            let backwards = if end.descending { " backwards" } else { "" };
            format!("{}{backwards}", index_name(&end.index))
        });
        let ends = ends.collect::<Vec<_>>().join(" and ");
        let rows = match self.keep {
            1 => "a row is".into(),
            keep => format!("{keep} rows are"),
        };
        plan.add(format_args!(
            "follow {ends} until {rows} found in table '{table}'{check}; \
             if that takes too long, {whole}"
        ));
        nested::explain(self.filter.as_deref(), source, plan)
    }

    /// Finds out what to look up in the indexes, if subqueries decide that.
    fn run_subqueries(&mut self, source: &mut Source) -> Result<()> {
        self.is_sample = false;
        if let Some(filter) = self.filter.as_deref() {
            let filter = nested::insert_values(&self.table, filter.clone(), &mut Some(source))?;
            let columns = columns(self.filter.as_deref(), &self.used);
            self.scan = Scan::new(&self.table, columns, lookup::find(&self.table, &filter));
            if self.keeps_encoded {
                self.scan.keep_encoded();
            }
        }
        Ok(())
    }

    pub fn next_with_id(&mut self, source: &mut Source) -> Result<Option<(RowId, Row)>> {
        let mut row = Row::new();
        let id = self.next_id_into(source, &mut row)?;
        Ok(id.map(|id| (id, row)))
    }

    /// Puts the next row into `row`, in place of what that had, and returns its id.
    pub fn next_id_into(&mut self, source: &mut Source, row: &mut Row) -> Result<Option<RowId>> {
        if self.is_sample {
            self.run_subqueries(source)?;
        }
        while let Some(id) = self.scan.next_into(source.pager, source.changes, row)? {
            // Many rows can be in memory already, or in the same page.
            source.pager.interrupter().check()?;
            self.check(row, self.scan.first_columns())?;
            if meets(&self.filter, row, source)? {
                self.scan.read_rest(source.pager, source.changes, row)?;
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// Finds the first rows in the order of an index, if only these are wanted. Returns the
    /// next of them.
    fn next_of_first(&mut self, source: &mut Source) -> Result<Option<Row>> {
        if !self.ends.is_empty() {
            let ends = std::mem::take(&mut self.ends);
            if let Some(rows) = self.find_first(source, &ends)? {
                self.first = rows;
                self.scan.only_changed();
            }
        }
        self.first.next(source.pager)
    }

    /// From now on, [`Read::encoded`] has the last row, if this reads the whole
    /// table or goes by lookups.
    pub fn keep_encoded(&mut self) {
        self.keeps_encoded = true;
        self.scan.keep_encoded();
    }

    /// The values of the last row, as they are encoded.
    pub fn encoded(&self) -> Result<Vec<&[u8]>> {
        self.scan.encoded()
    }

    /// How many rows this has looked at so far, about.
    pub fn count(&self) -> u64 {
        self.scan.count()
    }

    /// Makes sure that a row from the file fits its table. Only these columns have
    /// their values for certain.
    fn check(&self, row: &[Value], first: &[bool]) -> Result<()> {
        check_row(&self.table, row, first)
    }

    /// What it takes to read the table without this, if this is about to read all rows of a
    /// table in the file as they are there.
    pub fn whole_table(&self, source: &Source) -> Option<WholeTable> {
        let filter = self.filter.as_deref();
        if self.is_sample || !self.ends.is_empty() || filter.is_some_and(nested::has_subquery) {
            return None;
        }
        let (root, decoder) = self.scan.whole_table(source.changes)?;
        Some(WholeTable {
            root,
            decoder,
            table: self.table.clone(),
            filter: self.filter.clone(),
        })
    }
}

/// A table of which all rows are wanted that meet a condition without subqueries.
pub struct WholeTable {
    pub root: PageNo,
    pub decoder: Decoder,
    pub table: Arc<Table>,
    pub filter: Option<Arc<Expr<usize>>>,
}

/// Makes sure that a row from the file fits its table. Only the columns in `first` have
/// their values for certain.
pub fn check_row(table: &Table, row: &[Value], first: &[bool]) -> Result<()> {
    let mut columns = table.columns.iter().zip(row).zip(first);
    let fits = row.len() == table.columns.len()
        && columns.all(|((column, value), is_there)| match value {
            Value::Null => !is_there || !column.not_null,
            value => number::fits(value, column.data_type),
        });
    if fits {
        Ok(())
    } else {
        let message = format!("a row doesn't fit table '{}'", table.name);
        Err(Error::corrupt(message))
    }
}

/// The columns that a scan has to read.
fn columns(filter: Option<&Expr<usize>>, used: &[bool]) -> Columns {
    let mut first = vec![false; used.len()];
    if let Some(filter) = filter {
        expr::add_columns(filter, &mut first);
    }
    let all = first.iter().zip(used).map(|(first, used)| *first || *used);
    Columns {
        all: all.collect(),
        first,
    }
}

/// The first rows that a [`Read`] finds in the order of an index.
struct First<'r> {
    read: &'r Read,
    changes: &'r Changes,
    catalog: &'r Catalog,
    is_sample: bool,
    /// How many rows there are of the current order.
    count: u64,
    rows: Queue,
}

impl changes::Found for First<'_> {
    fn is_wanted(&mut self, pager: &mut Pager, row: &[Value]) -> Result<bool> {
        let source = &mut Source {
            pager,
            changes: self.changes,
            catalog: self.catalog,
            is_sample: self.is_sample,
        };
        let filter = &self.read.filter;
        let mut first = vec![false; row.len()];
        filter
            .iter()
            .for_each(|filter| expr::add_columns(filter, &mut first));
        self.read.check(row, &first)?;
        meets(filter, row, source)
    }

    fn add(&mut self, pager: &mut Pager, row: Row) -> Result<ControlFlow<()>> {
        self.rows.push(pager, row)?;
        self.count += 1;
        Ok(match self.count == self.read.keep {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        })
    }
}

impl Step for Read {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        if let Some(row) = self.next_of_first(source)? {
            return Ok(Some(row));
        }
        Ok(self.next_with_id(source)?.map(|(_, row)| row))
    }

    fn next_into(&mut self, source: &mut Source, row: &mut Row) -> Result<bool> {
        if let Some(first) = self.next_of_first(source)? {
            *row = first;
            return Ok(true);
        }
        Ok(self.next_id_into(source, row)?.is_some())
    }

    fn summarize(&mut self, source: &mut Source, groups: &mut Groups) -> Result<()> {
        if let Some(table) = self.whole_table(source)
            && parallel::summarize(source.pager, &table, groups, None)?
        {
            self.scan.skip_all();
        }
        Ok(())
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        self.explain(source, plan)
    }
}

fn check<E>(filter: &Option<E>) -> &'static str {
    match filter {
        Some(_) => ", and check the condition",
        None => "",
    }
}

fn meets<E: Borrow<Expr<usize>>>(
    filter: &Option<E>,
    row: &[Value],
    source: &mut Source,
) -> Result<bool> {
    Ok(match filter {
        Some(filter) => expr::is_true(filter.borrow(), row, source)?,
        None => true,
    })
}

/// Converts the values of a query to types that they can be used for.
pub fn widen(step: Box<dyn Step>, types: &[ExprType], wanted: &[ExprType]) -> Box<dyn Step> {
    let is_same = |(actual, wanted): (&ExprType, &ExprType)| actual.is_none() || actual == wanted;
    if types.iter().zip(wanted).all(is_same) {
        return step;
    }
    let columns = types.iter().zip(wanted).enumerate();
    let exprs = columns.map(|(place, (actual, wanted))| match wanted {
        Some(wanted) if !is_same((actual, &Some(*wanted))) => {
            expr::widen(Expr::Column(place), *wanted)
        }
        _ => Expr::Column(place),
    });
    Box::new(Calculate {
        exprs: exprs.collect(),
        input: step,
    })
}

/// Makes a row out of expressions.
struct Calculate {
    input: Box<dyn Step>,
    exprs: Vec<Expr<usize>>,
}

impl Step for Calculate {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        let Some(row) = self.input.next(source)? else {
            return Ok(None);
        };
        let mut values = Vec::with_capacity(self.exprs.len());
        for expr in &self.exprs {
            values.push(expr::evaluate(expr, &row, source)?);
        }
        Ok(Some(values))
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        // Every query does this in one way or another.
        nested::explain(&self.exprs, source, plan)?;
        self.input.explain(source, plan)
    }
}

pub struct Filter {
    pub input: Box<dyn Step>,
    pub filter: Expr<usize>,
    /// What this keeps.
    pub what: &'static str,
}

impl Step for Filter {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        while let Some(row) = self.input.next(source)? {
            if expr::is_true(&self.filter, &row, source)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        plan.add(format_args!("keep the {}", self.what));
        nested::explain([&self.filter], source, plan)?;
        self.input.explain(source, plan)
    }
}

struct Group {
    /// Is dropped once all of it has been read.
    input: Option<Box<dyn Step>>,
    groups: Groups,
}

impl Step for Group {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        if let Some(mut input) = self.input.take() {
            input.summarize(source, &mut self.groups)?;
            let mut row = Row::new();
            while input.next_into(source, &mut row)? {
                self.groups.push(source, &row)?;
            }
            self.groups.finish(source.pager)?;
        }
        self.groups.next(source.pager)
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        plan.add(match self.groups.has_keys() {
            true => "make groups in a hash table, and summarize each",
            false => "summarize all rows",
        });
        self.groups.explain(source, plan)?;
        match &self.input {
            Some(input) => input.explain(source, plan),
            None => Ok(()),
        }
    }
}

/// Leaves out rows that were there before.
pub struct Unique {
    /// Is dropped once all of it has been read.
    pub input: Option<Box<dyn Step>>,
    pub rows: Distinct,
}

impl Step for Unique {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        while let Some(input) = &mut self.input {
            match input.next(source)? {
                Some(row) => {
                    if let Some(row) = self.rows.push(source.pager, row)? {
                        return Ok(Some(row));
                    }
                }
                None => self.input = None,
            }
        }
        self.rows.next(source.pager)
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        plan.add("leave out duplicates with a hash table");
        match &self.input {
            Some(input) => input.explain(source, plan),
            None => Ok(()),
        }
    }
}

enum Sort {
    Unsorted(Box<dyn Step>, Sorter),
    Sorted(Sorted),
}

impl Step for Sort {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        if let Sort::Unsorted(input, sorter) = self {
            while let Some(row) = input.next(source)? {
                sorter.push(source.pager, row)?;
            }
            let sorter = std::mem::take(sorter);
            *self = Sort::Sorted(sorter.finish(source.pager)?);
        }
        match self {
            Sort::Sorted(rows) => rows.next(source.pager),
            Sort::Unsorted(..) => unreachable!("this has just been sorted"),
        }
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        if let Sort::Unsorted(input, sorter) = self {
            match sorter.keep() {
                Some(keep) => plan.add(format_args!("sort, and keep the first {keep}")),
                None => plan.add("sort"),
            }
            input.explain(source, plan)?;
        }
        Ok(())
    }
}

struct Limit {
    input: Box<dyn Step>,
    /// How many rows are still to be skipped.
    offset: u64,
    left: Option<u64>,
}

impl Step for Limit {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        if self.left == Some(0) {
            return Ok(None);
        }
        while self.offset > 0 {
            if self.input.next(source)?.is_none() {
                return Ok(None);
            }
            self.offset -= 1;
        }
        let row = self.input.next(source)?;
        if let Some(left) = &mut self.left {
            *left -= 1;
        }
        Ok(row)
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        let offset = match self.offset {
            0 => String::new(),
            offset => format!("skip {offset}, and "),
        };
        match self.left {
            Some(left) => plan.add(format_args!("{offset}stop after {left}")),
            None => plan.add(format_args!("{offset}take the rest")),
        }
        self.input.explain(source, plan)
    }
}

/// Takes away the columns that were only needed for sorting.
struct Shorten {
    input: Box<dyn Step>,
    width: usize,
}

impl Step for Shorten {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        let row = self.input.next(source)?;
        Ok(row.map(|mut row| {
            row.truncate(self.width);
            row
        }))
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        self.input.explain(source, plan)
    }
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::*;
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;
    use crate::{Database, QueryResult};

    fn run(db: &mut Database, sql: &str) -> Vec<Row> {
        match db.execute(sql) {
            Ok(QueryResult::Rows { rows, .. }) => rows,
            other => panic!("{sql}: {other:?}"),
        }
    }

    /// Runs a query with little memory or much, and returns how many blocks it
    /// put into a temporary file, which has to be gone at the end.
    fn run_with(db: &mut Database, disk: &SimDisk, memory: usize, sql: &str) -> (Vec<Row>, u64) {
        db.pager.set_memory(memory);
        let before = disk.temporary_blocks();
        let rows = run(db, sql);
        assert!(disk.sessions_with_temporary_files().is_empty(), "{sql}");
        (rows, disk.temporary_blocks() - before)
    }

    /// Runs random queries, and does the same in a simple way.
    #[test]
    fn sorting_and_limiting_give_the_right_rows() {
        let (mut compared, mut with_files) = (0, 0);
        for seed in 0..30 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
            db.execute("CREATE TABLE t (a INTEGER, b TEXT, c BOOLEAN)")
                .unwrap();
            let mut table = Vec::new();
            // More than are sorted at once if there is a limit.
            for _ in 0..[0, 1, 30, 3000][random.below(4) as usize] {
                let a = match random.below(8) {
                    0 => Value::Null,
                    _ => Value::Integer(random.below(30) as i64 - 15),
                };
                let b = match random.below(6) {
                    0 => Value::Null,
                    n => Value::Text("xy".repeat(n as usize)),
                };
                let c = match random.below(3) {
                    0 => Value::Null,
                    n => Value::Boolean(n == 1),
                };
                table.push(vec![a, b, c]);
            }
            let quoted = |value: &Value| match value {
                Value::Text(text) => format!("'{text}'"),
                other => other.to_string(),
            };
            let values: Vec<_> = table
                .iter()
                .map(|row| {
                    format!(
                        "({})",
                        row.iter().map(quoted).collect::<Vec<_>>().join(", ")
                    )
                })
                .collect();
            if !values.is_empty() {
                db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
                    .unwrap();
            }
            for _ in 0..40 {
                let distinct = random.below(3) == 0;
                let mut pick = || random.below(3) as usize;
                let list: Vec<_> = (0..=pick()).map(|_| pick()).collect();
                let names = ["a", "b", "c"];
                let mut order: Vec<(usize, bool)> =
                    (0..pick() + 1).map(|_| (pick(), pick() == 0)).collect();
                let memory = [1, 2000, 50_000, usize::MAX][random.below(4) as usize];
                if distinct {
                    order.retain(|(column, _)| list.contains(column));
                    // With little memory, new rows can come later than others.
                    order.extend(list.iter().map(|&column| (column, false)));
                }
                let count = |random: &mut Random| match random.below(3) {
                    0 => None,
                    1 => Some(random.below(5) as usize),
                    _ => Some(random.below(2000) as usize),
                };
                let (limit, offset) = (count(&mut random), count(&mut random));
                let mut sql = "SELECT ".to_string();
                if distinct {
                    sql += "DISTINCT ";
                }
                sql += &list
                    .iter()
                    .map(|&c| names[c])
                    .collect::<Vec<_>>()
                    .join(", ");
                sql += " FROM t";
                let keys: Vec<_> = order
                    .iter()
                    .map(|&(c, descending)| {
                        format!("{}{}", names[c], if descending { " DESC" } else { "" })
                    })
                    .collect();
                if !keys.is_empty() {
                    sql += &format!(" ORDER BY {}", keys.join(", "));
                }
                if let Some(limit) = limit {
                    sql += &format!(" LIMIT {limit}");
                }
                if let Some(offset) = offset {
                    sql += &format!(" OFFSET {offset}");
                }

                // Rows that are the same in the order stay as they were.
                let mut expected = table.clone();
                expected.sort_by(|a, b| {
                    let keys = order.iter().map(|&(c, descending)| {
                        let ordering = a[c].sort_cmp(&b[c]);
                        if descending {
                            ordering.reverse()
                        } else {
                            ordering
                        }
                    });
                    keys.fold(Ordering::Equal, Ordering::then)
                });
                let mut result: Vec<Row> = Vec::new();
                for row in expected {
                    let row: Row = list.iter().map(|&c| row[c].clone()).collect();
                    if !distinct || !result.contains(&row) {
                        result.push(row);
                    }
                }
                let result: Vec<_> = result
                    .into_iter()
                    .skip(offset.unwrap_or(0))
                    .take(limit.unwrap_or(usize::MAX))
                    .collect();
                let (found, blocks) = run_with(&mut db, &disk, memory, &sql);
                assert_eq!(found, result, "seed {seed}, memory {memory}: {sql}");
                assert!(memory < usize::MAX || blocks == 0, "{sql}");
                compared += result.len();
                with_files += u32::from(blocks > 0);
            }
        }
        assert!(compared > 50_000, "{compared}");
        assert!(with_files > 200, "{with_files}");
    }

    /// Groups random rows, and does the same in a simple way.
    #[test]
    fn groups_have_the_right_totals() {
        let (mut compared, mut with_files) = (0, 0);
        for seed in 0..40 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
            db.execute("CREATE TABLE t (a INTEGER, b INTEGER, c TEXT)")
                .unwrap();
            let mut table: Vec<Row> = Vec::new();
            for _ in 0..[0, 1, 20, 300][random.below(4) as usize] {
                let mut number = |range: u64| match random.below(range) {
                    0 => Value::Null,
                    n => Value::Integer(n as i64 - 3),
                };
                let (a, b) = (number(5), number(8));
                let c = match random.below(4) {
                    0 => Value::Null,
                    n => Value::Text("x".repeat(n as usize)),
                };
                let text = match &c {
                    Value::Text(text) => format!("'{text}'"),
                    other => other.to_string(),
                };
                db.execute(&format!("INSERT INTO t VALUES ({a}, {b}, {text})"))
                    .unwrap();
                table.push(vec![a, b, c]);
            }
            for _ in 0..30 {
                let names = ["a", "b", "c"];
                let keys: Vec<usize> = (0..3).filter(|_| random.below(2) == 0).collect();
                let wanted: Vec<(u64, usize, bool)> = (0..=random.below(3))
                    .map(|_| {
                        (
                            random.below(5),
                            random.below(3) as usize,
                            random.below(2) == 0,
                        )
                    })
                    .map(|(f, column, distinct)| {
                        (f, if f == 2 { column % 2 } else { column }, distinct)
                    })
                    .collect();
                let mut items: Vec<String> = keys.iter().map(|&key| names[key].into()).collect();
                items.extend(wanted.iter().map(|&(function, column, distinct)| {
                    let function = match function {
                        0 => return "COUNT(*)".into(),
                        1 => "COUNT",
                        2 => "SUM",
                        3 => "MIN",
                        _ => "MAX",
                    };
                    let distinct = if distinct { "DISTINCT " } else { "" };
                    format!("{function}({distinct}{})", names[column])
                }));
                let mut sql = format!("SELECT {} FROM t", items.join(", "));
                if !keys.is_empty() {
                    let keys = items[..keys.len()].join(", ");
                    sql += &format!(" GROUP BY {keys}");
                }
                let having = random.below(3) as i64;
                if having > 0 {
                    sql += &format!(" HAVING COUNT(*) > {having}");
                }
                if !keys.is_empty() {
                    sql += &format!(" ORDER BY {}", items[..keys.len()].join(", "));
                }

                let mut groups: Vec<(Row, Vec<&Row>)> = Vec::new();
                if keys.is_empty() {
                    groups.push((Vec::new(), Vec::new()));
                }
                for row in &table {
                    let key: Row = keys.iter().map(|&key| row[key].clone()).collect();
                    match groups.iter_mut().find(|(other, _)| *other == key) {
                        Some((_, rows)) => rows.push(row),
                        None => groups.push((key, vec![row])),
                    }
                }
                groups.retain(|(_, rows)| having == 0 || rows.len() as i64 > having);
                groups.sort_by(|(a, _), (b, _)| {
                    let pairs = a.iter().zip(b);
                    pairs
                        .map(|(a, b)| a.sort_cmp(b))
                        .fold(Ordering::Equal, Ordering::then)
                });
                let expected: Vec<Row> = groups
                    .into_iter()
                    .map(|(mut row, rows)| {
                        for &(function, column, distinct) in &wanted {
                            let values = rows.iter().map(|row| row[column].clone());
                            let mut values: Vec<_> = values.filter(|v| *v != Value::Null).collect();
                            values.sort_by(Value::sort_cmp);
                            if distinct {
                                values.dedup();
                            }
                            row.push(match function {
                                0 => Value::Integer(rows.len() as i64),
                                1 => Value::Integer(values.len() as i64),
                                _ if values.is_empty() => Value::Null,
                                2 => Value::Integer(
                                    values
                                        .iter()
                                        .map(|value| match value {
                                            Value::Integer(i) => *i,
                                            other => panic!("{other:?}"),
                                        })
                                        .sum(),
                                ),
                                3 => values.swap_remove(0),
                                _ => values.pop().unwrap(),
                            });
                        }
                        row
                    })
                    .collect();
                let memory = [1, 2000, 20_000, usize::MAX][random.below(4) as usize];
                let (found, blocks) = run_with(&mut db, &disk, memory, &sql);
                assert_eq!(found, expected, "seed {seed}, memory {memory}: {sql}");
                compared += expected.len();
                with_files += u32::from(blocks > 0);
            }
        }
        assert!(compared > 5_000, "{compared}");
        assert!(with_files > 200, "{with_files}");
    }

    /// A limit without sorting doesn't read more than it needs.
    #[test]
    fn a_limit_stops_early() {
        let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
        db.execute("CREATE TABLE t (a INTEGER)").unwrap();
        db.execute("INSERT INTO t VALUES (1), (2), (2), (0), (5)")
            .unwrap();
        let sql = "SELECT DISTINCT 10 / a FROM t";
        assert!(db.execute(sql).is_err());
        let rows = run(&mut db, &format!("{sql} LIMIT 1 OFFSET 1"));
        assert_eq!(rows, [[Value::Integer(5)]]);
        assert!(run(&mut db, &format!("{sql} LIMIT 0")).is_empty());
    }

    /// Without an order, all rows are there once, if only in another order.
    #[test]
    fn many_distinct_rows_need_little_memory() {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        // Some rows are larger than a block, or than most of the memory.
        let values: Vec<_> = (0..3000)
            .map(|i| {
                format!(
                    "({}, '{}')",
                    i % 1000,
                    "x".repeat(if i % 1000 == 7 { 900 } else { i % 10 })
                )
            })
            .collect();
        db.execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
            .unwrap();
        for memory in [1, 3000, 30_000] {
            let (mut found, blocks) =
                run_with(&mut db, &disk, memory, "SELECT DISTINCT a, b FROM t");
            // Parts that are too large are divided, not read again and again.
            assert!(blocks > 0 && blocks < 10_000, "{blocks}");
            found.sort_by(|a, b| a[0].sort_cmp(&b[0]));
            let numbers: Vec<_> = found.iter().map(|row| row[0].clone()).collect();
            assert_eq!(numbers, (0..1000).map(Value::Integer).collect::<Vec<_>>());

            let sql =
                "SELECT COUNT(DISTINCT a), COUNT(DISTINCT b), SUM(DISTINCT a), COUNT(*) FROM t";
            let (found, blocks) = run_with(&mut db, &disk, memory, sql);
            assert!(blocks > 0);
            assert_eq!(found, [[1000, 11, 499_500, 3000].map(Value::Integer)]);
        }
        // The texts that aggregates hold take up memory too.
        for (aggregate, needs_file) in [("COUNT(b)", false), ("MAX('a long text, and' || b)", true)]
        {
            let sql = format!("SELECT a % 100, {aggregate} FROM t GROUP BY a % 100");
            let (found, blocks) = run_with(&mut db, &disk, 15_000, &sql);
            assert_eq!((found.len(), blocks > 0), (100, needs_file), "{sql}");
        }
        // A query that fails or stops early leaves nothing behind either.
        db.pager.set_memory(1000);
        assert!(
            db.execute("SELECT DISTINCT a, 1 / (a - 999) FROM t ORDER BY b")
                .is_err()
        );
        assert!(disk.sessions_with_temporary_files().is_empty());
        let (found, _) = run_with(
            &mut db,
            &disk,
            1000,
            "SELECT DISTINCT b FROM t ORDER BY b LIMIT 1",
        );
        assert_eq!(found, [[Value::Text(String::new())]]);
    }

    /// Queries for a few large rows neither read nor write many others.
    #[test]
    fn the_first_rows_can_be_large() {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, a TEXT)")
            .unwrap();
        let mut random = Random::new(1);
        for id in 0..300 {
            let values = [
                id.into(),
                (id * 7 % 300).into(),
                random.noise(20_000).into(),
            ];
            db.execute_with("INSERT INTO t VALUES (?, ?, ?)", &values)
                .unwrap();
        }
        for (column, steps, most) in [("id", 8000, 2500), ("n", 0, 15_000)] {
            let sql = format!("SELECT {column}, a FROM t ORDER BY {column} LIMIT 10");
            db.interrupter().interrupt_after(steps);
            let (found, blocks) = run_with(&mut db, &disk, 50_000, &sql);
            db.interrupter().interrupt_after(0);
            let found: Vec<_> = found.iter().map(|row| row[0].clone()).collect();
            assert_eq!(found, (0..10).map(Value::Integer).collect::<Vec<_>>());
            // All rows together need about 30,000 blocks.
            assert!(blocks > 0 && blocks < most, "{column}: {blocks}");
        }
    }

    /// Joins are done in blocks if the rows don't fit in memory.
    #[test]
    fn joins_need_little_memory() {
        let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
        db.execute_script("CREATE TABLE t (a INTEGER, b TEXT); CREATE TABLE u (a INTEGER)")
            .unwrap();
        for i in 0..40 {
            db.execute(&format!("INSERT INTO t VALUES ({i}, 'row {i}')"))
                .unwrap();
            db.execute(&format!("INSERT INTO u VALUES ({})", i % 20))
                .unwrap();
        }
        for memory in [0, 500, 1 << 20] {
            db.pager.set_memory(memory);
            for (sql, expected) in [
                (
                    "SELECT COUNT(*), COUNT(u.a) FROM t LEFT JOIN u ON t.a = u.a",
                    [60, 40],
                ),
                (
                    "SELECT COUNT(*), COUNT(u.a) FROM t LEFT JOIN u ON t.a < u.a",
                    [401, 380],
                ),
                (
                    "SELECT COUNT(*), SUM(u.a) FROM t, u WHERE t.a = 1 + u.a",
                    [40, 380],
                ),
            ] {
                let QueryResult::Rows { rows, .. } = db.execute(sql).unwrap() else {
                    panic!("{sql}");
                };
                assert_eq!(rows, [expected.map(Value::Integer)], "{sql}, {memory}");
            }
        }
    }

    /// Combining queries gives the same rows if they don't fit in memory.
    #[test]
    fn combined_queries_need_little_memory() {
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        for i in 0..600 {
            let (a, b) = (i * 7 % 200, i % 3);
            db.execute(&format!("INSERT INTO t VALUES ({a}, '{b}')"))
                .unwrap();
        }
        let mut with_files = 0;
        for memory in [0, 1000, 5000, 1 << 20] {
            for (sql, count) in [
                ("SELECT a FROM t UNION SELECT a + 100 FROM t", 300),
                ("SELECT a FROM t INTERSECT SELECT a + 100 FROM t", 100),
                ("SELECT a FROM t EXCEPT SELECT a + 100 FROM t", 100),
                (
                    "SELECT a FROM t INTERSECT SELECT a + 50 FROM t INTERSECT SELECT a + 90 FROM t",
                    110,
                ),
                (
                    "SELECT a FROM t EXCEPT SELECT a + 190 FROM t EXCEPT SELECT a - 190 FROM t",
                    180,
                ),
            ] {
                let (mut rows, blocks) = run_with(&mut db, &disk, memory, sql);
                with_files += u32::from(blocks > 0);
                rows.sort_by_key(|row| format!("{row:?}"));
                let different = rows.windows(2).all(|pair| pair[0] != pair[1]);
                assert!(different, "{sql}, {memory}");
                assert_eq!(rows.len(), count, "{sql}, {memory}");
            }
        }
        assert!(with_files >= 10, "{with_files}");
    }
}
