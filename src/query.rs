//! Runs queries.
//!
//! A query is a chain of steps. Each asks the one before it for a row whenever
//! it needs one, so no more rows are read than necessary, and only those steps
//! that need many rows at once keep them in memory.

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::catalog::{Catalog, Table};
use crate::changes::{Changes, RowId, Scan};
use crate::error::{Error, Result};
use crate::expr;
use crate::lookup;
use crate::sql::ast::{Column, Expr, Item, OrderBy, Select};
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
                exprs.push(expr::bind(expr, &resolve)?.0);
                columns.push(name);
            }
        }
    }

    let step: Box<dyn Step> = match table {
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
    let limit = plan_count(select.limit, "LIMIT")?;
    let offset = plan_count(select.offset, "OFFSET")?.unwrap_or(0);

    // Often the result is just the rows of the table.
    let table_width = table.map_or(0, |table| table.columns.len());
    let mut places = exprs.iter().enumerate();
    let is_same = exprs.len() == table_width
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
                let place = usize::try_from(*number).ok().and_then(|n| n.checked_sub(1));
                let place = place.filter(|&place| place < columns.len());
                Some(place.ok_or_else(|| {
                    Error::Semantic(format!("the result has no column {number} to sort by"))
                })?)
            }
            Expr::Column(name) => {
                let mut places = (0..columns.len()).filter(|&place| columns[place] == *name);
                let place = places.next();
                if place.is_some_and(|first| places.any(|other| exprs[other] != exprs[first])) {
                    return Err(Error::Semantic(format!(
                        "'{name}' in ORDER BY could be any of several columns of the result"
                    )));
                }
                place
            }
            _ => None,
        };
        let place = match place {
            Some(place) => place,
            None => {
                let expr = expr::bind(expr, resolve)?.0;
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
