//! Runs queries.
//!
//! A query is a chain of steps. Each asks the one before it for a row whenever
//! it needs one, so no more rows are read than necessary, and only those steps
//! that need many rows at once keep them in memory.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::catalog::{Catalog, Table};
use crate::changes::{Changes, RowId, Scan};
use crate::error::{Error, Result};
use crate::expr;
use crate::lookup;
use crate::sql::ast::{Aggregate, Column, Expr, Item, OrderBy, Select, Summary};
use crate::storage::pager::Pager;
use crate::value::{DataType, Value};

/// What a query reads from.
pub struct Source<'a> {
    pub pager: &'a mut Pager,
    pub changes: &'a Changes,
}

pub type Row = Vec<Value>;

pub trait Step {
    /// The next row, or `None` if there are no more.
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>>;
}

pub struct Query {
    /// The names of the result's columns.
    pub columns: Vec<String>,
    pub step: Box<dyn Step>,
}

/// Checks a query against the catalog, and decides how to run it.
pub fn plan(catalog: &Catalog, select: Select) -> Result<Query> {
    let table = select.table.map(|name| catalog.table(&name)).transpose()?;
    let resolve = |name: &str| match table {
        Some(table) => table.resolve(name),
        None => Err(Error::Semantic(format!(
            "there is no column '{name}' without a table"
        ))),
    };

    let (mut columns, mut exprs) = (Vec::new(), Vec::new());
    for item in select.items {
        match (item, table) {
            (Item::All, None) => {
                return Err(Error::Semantic("'*' needs a table to read from".into()));
            }
            (Item::All, Some(table)) => {
                columns.extend(table.columns.iter().map(|column| column.name.clone()));
                exprs.extend((0..table.columns.len()).map(Expr::Column));
            }
            (Item::Expr(expr, name), _) => {
                exprs.push(expr::bind_with_aggregates(expr, &resolve)?.0);
                columns.push(name);
            }
        }
    }

    let mut step: Box<dyn Step> = match table {
        Some(table) => Box::new(Read::new(table, select.filter)?),
        None => {
            let filter = select.filter;
            let filter = filter.map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &resolve));
            Box::new(Once {
                filter: filter.transpose()?,
                done: false,
            })
        }
    };
    let width = exprs.len();
    let order = plan_order(
        select.order,
        select.distinct,
        &columns,
        &mut exprs,
        &resolve,
    )?;
    let keys = plan_keys(select.group, &columns, &exprs, &resolve)?;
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
    if has_groups {
        // From here on, expressions use the columns of the groups.
        let names = |index: usize| match table {
            Some(table) => &table.columns[index].name[..],
            None => unreachable!("there are no columns without a table"),
        };
        let mut aggregates = Vec::new();
        let mut regrouped = Vec::with_capacity(exprs.len());
        for expr in exprs {
            regrouped.push(regroup(expr, &keys, &mut aggregates, &names)?);
        }
        exprs = regrouped;
        let filter = group_filter
            .map(|filter| regroup(filter, &keys, &mut aggregates, &names))
            .transpose()?;
        step = Box::new(Group {
            input: Some(step),
            keys,
            aggregates,
            groups: Vec::new().into_iter(),
        });
        if let Some(filter) = filter {
            step = Box::new(Filter {
                input: step,
                filter,
            });
        }
    }
    let limit = plan_count(select.limit, "LIMIT")?;
    let offset = plan_count(select.offset, "OFFSET")?.unwrap_or(0);

    // Often the result is just the rows of the table.
    let table_width = table.map_or(0, |table| table.columns.len());
    let mut places = exprs.iter().enumerate();
    let is_same = !has_groups
        && exprs.len() == table_width
        && places.all(|(place, expr)| matches!(expr, Expr::Column(index) if *index == place));
    let has_more = exprs.len() > width;
    let mut step = match is_same {
        true => step,
        false => Box::new(Calculate { input: step, exprs }),
    };
    if select.distinct {
        step = Box::new(Distinct {
            input: step,
            seen: HashSet::new(),
        });
    }
    if !order.is_empty() {
        step = Box::new(Sort {
            input: Some(step),
            order,
            // No row after these can be in the result.
            keep: limit.map(|limit| limit.saturating_add(offset)),
            rows: Vec::new().into_iter(),
        });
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
    Ok(Query { columns, step })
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
    let mut places = (0..columns.len()).filter(|&place| columns[place] == name);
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
    resolve: &dyn Fn(&str) -> Result<(usize, DataType)>,
) -> Result<Vec<Expr<usize>>> {
    let mut keys = Vec::with_capacity(group.len());
    for expr in group {
        let place = match &expr {
            Expr::Literal(Value::Integer(number)) => {
                Some(place_of_number(*number, columns.len(), "GROUP BY")?)
            }
            Expr::Column(name) if resolve(name).is_err() => {
                place_of_name(name, columns, exprs, "GROUP BY")?
            }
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
            None => expr::bind(expr, resolve)?.0,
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
fn regroup<'n>(
    expr: Expr<usize>,
    keys: &[Expr<usize>],
    aggregates: &mut Vec<Aggregate<usize>>,
    names: &dyn Fn(usize) -> &'n str,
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

/// A column to sort by, and whether the order is turned around.
type SortKey = (usize, bool);

/// Finds out which columns to sort by. What isn't in the result is added to
/// `exprs`, which starts with the result's expressions.
fn plan_order(
    order: Vec<OrderBy>,
    distinct: bool,
    columns: &[String],
    exprs: &mut Vec<Expr<usize>>,
    resolve: &dyn Fn(&str) -> Result<(usize, DataType)>,
) -> Result<Vec<SortKey>> {
    let mut keys = Vec::with_capacity(order.len());
    for OrderBy { expr, descending } in order {
        // A number or a name by itself means a column of the result first.
        let place = match &expr {
            Expr::Literal(Value::Integer(number)) => {
                Some(place_of_number(*number, columns.len(), "ORDER BY")?)
            }
            Expr::Column(name) => place_of_name(name, columns, exprs, "ORDER BY")?,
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
fn plan_count(count: Option<Expr>, user: &str) -> Result<Option<u64>> {
    let Some(count) = count else {
        return Ok(None);
    };
    let no_columns = |name: &str| {
        Err(Error::Semantic(format!(
            "{user} can't depend on a column, but found '{name}'"
        )))
    };
    let count = expr::bind_as(count, DataType::Integer, user, &no_columns)?;
    match expr::evaluate(&count, &[])? {
        Value::Integer(count) => match u64::try_from(count) {
            Ok(count) => Ok(Some(count)),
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
    fn next(&mut self, _: &mut Source) -> Result<Option<Row>> {
        let first = !std::mem::replace(&mut self.done, true);
        Ok((first && meets(&self.filter, &[])?).then(Row::new))
    }
}

/// Reads the rows of a table that meet a condition. Reads only some of the
/// others if an index helps.
pub struct Read {
    scan: Scan,
    table: String,
    columns: Vec<Column>,
    filter: Option<Expr<usize>>,
}

impl Read {
    pub fn new(table: &Table, filter: Option<Expr>) -> Result<Read> {
        let resolve = |name: &str| table.resolve(name);
        let filter = filter.map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &resolve));
        let filter = filter.transpose()?;
        let lookup = filter
            .as_ref()
            .and_then(|filter| lookup::find(table, filter));
        Ok(Read {
            scan: Scan::new(table.id, lookup),
            table: table.name.clone(),
            columns: table.columns.clone(),
            filter,
        })
    }

    pub fn next_with_id(&mut self, source: &mut Source) -> Result<Option<(RowId, Row)>> {
        while let Some((id, row)) = self.scan.next(source.pager, source.changes)? {
            self.check(&row)?;
            if meets(&self.filter, &row)? {
                return Ok(Some((id, row)));
            }
        }
        Ok(None)
    }

    /// Makes sure that a row from the file fits its table.
    fn check(&self, row: &[Value]) -> Result<()> {
        let mut columns = self.columns.iter().zip(row);
        let fits = row.len() == self.columns.len()
            && columns.all(|(column, value)| match value.data_type() {
                Some(data_type) => data_type == column.data_type,
                None => !column.not_null,
            });
        if fits {
            Ok(())
        } else {
            let message = format!("a row doesn't fit table '{}'", self.table);
            Err(Error::corrupt(message))
        }
    }
}

impl Step for Read {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        Ok(self.next_with_id(source)?.map(|(_, row)| row))
    }
}

fn meets(filter: &Option<Expr<usize>>, row: &[Value]) -> Result<bool> {
    Ok(match filter {
        Some(filter) => expr::truth(filter, row)? == Some(true),
        None => true,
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
            values.push(expr::evaluate(expr, &row)?);
        }
        Ok(Some(values))
    }
}

struct Filter {
    input: Box<dyn Step>,
    filter: Expr<usize>,
}

impl Step for Filter {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        while let Some(row) = self.input.next(source)? {
            if expr::truth(&self.filter, &row)? == Some(true) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

/// Makes one row of all that have the same keys, where `NULL`s are the same. Its
/// columns are the keys and then the aggregates. Without keys, there is always
/// one row.
struct Group {
    /// Is dropped once all of it has been read.
    input: Option<Box<dyn Step>>,
    keys: Vec<Expr<usize>>,
    aggregates: Vec<Aggregate<usize>>,
    groups: std::vec::IntoIter<Row>,
}

impl Group {
    fn read(&self, mut input: Box<dyn Step>, source: &mut Source) -> Result<Vec<Row>> {
        let start = || self.aggregates.iter().map(Total::new).collect();
        // The groups are in the order of their first rows.
        let mut numbers: HashMap<Row, usize> = HashMap::new();
        let mut totals: Vec<Vec<Total>> = Vec::new();
        if self.keys.is_empty() {
            numbers.insert(Vec::new(), 0);
            totals.push(start());
        }
        while let Some(row) = input.next(source)? {
            let keys = self.keys.iter().map(|key| expr::evaluate(key, &row));
            let keys: Row = keys.collect::<Result<_>>()?;
            let number = *numbers.entry(keys).or_insert(totals.len());
            if number == totals.len() {
                totals.push(start());
            }
            for (aggregate, total) in self.aggregates.iter().zip(&mut totals[number]) {
                match &aggregate.operand {
                    Some(operand) => total.add(expr::evaluate(operand, &row)?),
                    None => total.count += 1,
                }
            }
        }
        let mut groups = vec![Row::new(); totals.len()];
        for (keys, number) in numbers {
            groups[number] = keys;
        }
        for (group, totals) in groups.iter_mut().zip(totals) {
            for (aggregate, total) in self.aggregates.iter().zip(totals) {
                group.push(total.finish(aggregate.function)?);
            }
        }
        Ok(groups)
    }
}

impl Step for Group {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        if let Some(input) = self.input.take() {
            self.groups = self.read(input, source)?.into_iter();
        }
        Ok(self.groups.next())
    }
}

/// What an aggregate has found in a group so far.
struct Total {
    /// How many values there were, without `NULL`s.
    count: i64,
    /// Is wider than the result, so that the order of the values doesn't decide
    /// whether they fit.
    sum: i128,
    /// The smallest or largest value, if that is wanted.
    extreme: Option<(Ordering, Value)>,
    /// The values so far, if equal ones count only once.
    seen: Option<HashSet<Value>>,
}

impl Total {
    fn new(aggregate: &Aggregate<usize>) -> Total {
        let extreme = match aggregate.function {
            Summary::Min => Some((Ordering::Less, Value::Null)),
            Summary::Max => Some((Ordering::Greater, Value::Null)),
            Summary::Count | Summary::Sum => None,
        };
        Total {
            count: 0,
            sum: 0,
            // This makes no difference for the smallest and largest value.
            seen: (aggregate.distinct && extreme.is_none()).then(HashSet::new),
            extreme,
        }
    }

    fn add(&mut self, value: Value) {
        if value == Value::Null {
            return;
        }
        if let Some(seen) = &mut self.seen
            && !seen.insert(value.clone())
        {
            return;
        }
        self.count += 1;
        if let Value::Integer(number) = value {
            self.sum += i128::from(number);
        }
        if let Some((wanted, extreme)) = &mut self.extreme
            && (*extreme == Value::Null || value.sort_cmp(extreme) == *wanted)
        {
            *extreme = value;
        }
    }

    fn finish(self, function: Summary) -> Result<Value> {
        Ok(match (function, self.extreme) {
            (Summary::Count, _) => Value::Integer(self.count),
            (_, Some((_, extreme))) => extreme,
            _ if self.count == 0 => Value::Null,
            _ => Value::Integer(i64::try_from(self.sum).map_err(|_| {
                Error::Arithmetic(format!("a SUM of {} is out of range", self.sum))
            })?),
        })
    }
}

/// Leaves out rows that were there before. `NULL`s count as the same.
struct Distinct {
    input: Box<dyn Step>,
    seen: HashSet<Row>,
}

impl Step for Distinct {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        while let Some(row) = self.input.next(source)? {
            if !self.seen.contains(&row) {
                self.seen.insert(row.clone());
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

struct Sort {
    /// Is dropped once all of it has been read.
    input: Option<Box<dyn Step>>,
    order: Vec<SortKey>,
    /// How many rows are needed at most.
    keep: Option<u64>,
    rows: std::vec::IntoIter<Row>,
}

impl Sort {
    fn read(&self, mut input: Box<dyn Step>, source: &mut Source) -> Result<Vec<Row>> {
        let keep = self.keep.and_then(|keep| usize::try_from(keep).ok());
        let compare = |a: &Row, b: &Row| compare(&self.order, a, b);
        let mut rows = Vec::new();
        if keep == Some(0) {
            return Ok(rows);
        }
        while let Some(row) = input.next(source)? {
            rows.push(row);
            // Doing this only once in a while makes it cheap for each row.
            if let Some(keep) = keep
                && rows.len() >= keep.saturating_mul(2).max(1000)
            {
                rows.sort_by(compare);
                rows.truncate(keep);
            }
        }
        rows.sort_by(compare);
        rows.truncate(keep.unwrap_or(usize::MAX));
        Ok(rows)
    }
}

fn compare(order: &[SortKey], a: &Row, b: &Row) -> Ordering {
    for &(column, descending) in order {
        let ordering = a[column].sort_cmp(&b[column]);
        if ordering.is_ne() {
            return if descending {
                ordering.reverse()
            } else {
                ordering
            };
        }
    }
    Ordering::Equal
}

impl Step for Sort {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        if let Some(input) = self.input.take() {
            self.rows = self.read(input, source)?.into_iter();
        }
        Ok(self.rows.next())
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
}

#[cfg(test)]
mod tests {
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

    /// Runs random queries, and does the same in a simple way.
    #[test]
    fn sorting_and_limiting_give_the_right_rows() {
        let mut compared = 0;
        for seed in 0..30 {
            let mut random = Random::new(seed);
            let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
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
                if distinct {
                    order.retain(|(column, _)| list.contains(column));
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
                let found = run(&mut db, &sql);
                assert_eq!(found, result, "seed {seed}: {sql}");
                compared += result.len();
            }
        }
        assert!(compared > 50_000, "{compared}");
    }

    /// Groups random rows, and does the same in a simple way.
    #[test]
    fn groups_have_the_right_totals() {
        let mut compared = 0;
        for seed in 0..40 {
            let mut random = Random::new(seed);
            let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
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
                assert_eq!(run(&mut db, &sql), expected, "seed {seed}: {sql}");
                compared += expected.len();
            }
        }
        assert!(compared > 5_000, "{compared}");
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
}
