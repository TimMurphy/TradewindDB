//! Finds rows that are the same, and summarizes groups of them.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use crate::decimal::{MAX_DIGITS, Sum};
use crate::error::{Error, Result};
use crate::expr;
use crate::nested;
use crate::number;
use crate::query::{Plan, Row, Source};
use crate::runs::{Parts, Run, size};
use crate::sql::ast::{Aggregate, Expr, Summary};
use crate::storage::pager::Pager;
use crate::value::Value;

/// What a hash table needs for an entry, about, other than its row.
pub const ENTRY: usize = 16;

/// Leaves out rows that were there before. `NULL`s count as the same.
#[derive(Default)]
pub struct Distinct {
    seen: HashSet<Row>,
    /// How much memory these take up.
    used: usize,
    /// Rows that weren't among these when there was no more space.
    parts: Parts,
    /// The part that is being read.
    part: Run,
}

impl Distinct {
    /// Returns the row if it is new. If that isn't known yet, it comes later,
    /// from [`Distinct::next`].
    pub fn push(&mut self, pager: &mut Pager, row: Row) -> Result<Option<Row>> {
        if self.seen.contains(&row) {
            return Ok(None);
        }
        // There is space for at least one, so this always gets anywhere.
        if self.used > pager.memory() {
            self.parts.push(pager, &row, &row)?;
            return Ok(None);
        }
        self.used += size(&row) + ENTRY;
        self.seen.insert(row.clone());
        Ok(Some(row))
    }

    /// The next of the new rows that [`Distinct::push`] hasn't returned. To be
    /// called after the last row has been added.
    pub fn next(&mut self, pager: &mut Pager) -> Result<Option<Row>> {
        loop {
            while let Some(row) = self.part.next(pager)? {
                if let Some(row) = self.push(pager, row)? {
                    return Ok(Some(row));
                }
            }
            self.seen = HashSet::new();
            self.used = 0;
            match self.parts.next(pager)? {
                Some(part) => self.part = part,
                None => return Ok(None),
            }
        }
    }
}

/// Makes one row of all that have the same keys, where `NULL`s are the same. Its
/// columns are the keys and then the aggregates. Without keys, there is always
/// one row.
///
/// Rows are first changed to what the groups need of them: the keys, and then
/// `NULL` and the operand of each aggregate. Operands with `DISTINCT` are left
/// out, and have rows of their own, with the keys, the number of the aggregate,
/// and the operand. So they can go through [`Distinct`] first.
pub struct Groups {
    keys: Vec<Expr<usize>>,
    aggregates: Vec<Aggregate<usize>>,
    /// The place of each group in `totals`.
    places: HashMap<Row, usize>,
    totals: Vec<Vec<Total>>,
    /// How much memory all of this takes up.
    used: usize,
    /// Rows of groups that weren't there when there was no more space.
    parts: Parts,
    distinct: Distinct,
    /// Groups that are done.
    done: std::vec::IntoIter<Row>,
}

impl Groups {
    pub fn new(keys: Vec<Expr<usize>>, aggregates: Vec<Aggregate<usize>>) -> Groups {
        let mut groups = Groups {
            keys,
            aggregates,
            places: HashMap::new(),
            totals: Vec::new(),
            used: 0,
            parts: Parts::default(),
            distinct: Distinct::default(),
            done: Vec::new().into_iter(),
        };
        if groups.keys.is_empty() {
            groups.start(Vec::new());
        }
        groups
    }

    pub fn has_keys(&self) -> bool {
        !self.keys.is_empty()
    }

    /// Shows the subqueries in what this evaluates.
    pub fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        let operands = self.aggregates.iter().flat_map(|a| &a.operand);
        nested::explain(self.keys.iter().chain(operands), source, plan)
    }

    fn start(&mut self, keys: Row) -> usize {
        self.used += size(&keys) + ENTRY + self.aggregates.len() * size_of::<Total>();
        self.places.insert(keys, self.totals.len());
        let totals = self.aggregates.iter().map(Total::new);
        self.totals.push(totals.collect());
        self.totals.len() - 1
    }

    /// Adds a row of the query.
    pub fn push(&mut self, source: &mut Source, row: &[Value]) -> Result<()> {
        let mut changed = Vec::with_capacity(self.keys.len() + 1 + self.aggregates.len());
        for key in &self.keys {
            changed.push(expr::evaluate(key, row, source)?);
        }
        changed.push(Value::Null);
        let mut distinct = Vec::new();
        for (number, aggregate) in self.aggregates.iter().enumerate() {
            let value = match &aggregate.operand {
                Some(operand) => expr::evaluate(operand, row, source)?,
                None => Value::Null,
            };
            if !is_distinct(aggregate) {
                changed.push(value);
                continue;
            }
            changed.push(Value::Null);
            if value != Value::Null {
                let mut row = changed[..self.keys.len()].to_vec();
                row.extend([Value::Integer(number as i64), value]);
                distinct.push(row);
            }
        }
        self.add(source.pager, changed)?;
        for row in distinct {
            if let Some(row) = self.distinct.push(source.pager, row)? {
                self.add(source.pager, row)?;
            }
        }
        Ok(())
    }

    /// Adds a row that has already been changed.
    fn add(&mut self, pager: &mut Pager, mut row: Row) -> Result<()> {
        let count = self.keys.len();
        let place = match self.places.get(&row[..count]) {
            Some(place) => *place,
            // There is space for at least one, so this always gets anywhere.
            None if self.used > pager.memory() => {
                return self.parts.push(pager, &row[..count], &row);
            }
            None => self.start(row[..count].to_vec()),
        };
        let totals = &mut self.totals[place];
        if let Value::Integer(number) = row[count] {
            totals[number as usize].add(row.swap_remove(count + 1));
            return Ok(());
        }
        let values = row.drain(count + 1..);
        for ((aggregate, total), value) in self.aggregates.iter().zip(totals).zip(values) {
            match aggregate.operand {
                Some(_) => self.used += total.add(value),
                None => total.count += 1,
            }
        }
        Ok(())
    }

    /// To be called after the last row.
    pub fn finish(&mut self, pager: &mut Pager) -> Result<()> {
        while let Some(row) = self.distinct.next(pager)? {
            self.add(pager, row)?;
        }
        self.finish_part()
    }

    /// Calculates the results of the groups in memory, in the order of their
    /// first rows.
    fn finish_part(&mut self) -> Result<()> {
        let mut groups = vec![Row::new(); self.totals.len()];
        for (keys, place) in std::mem::take(&mut self.places) {
            groups[place] = keys;
        }
        for (group, totals) in groups.iter_mut().zip(std::mem::take(&mut self.totals)) {
            for (aggregate, total) in self.aggregates.iter().zip(totals) {
                group.push(total.finish(aggregate.function)?);
            }
        }
        self.done = groups.into_iter();
        self.used = 0;
        Ok(())
    }

    /// The next group.
    pub fn next(&mut self, pager: &mut Pager) -> Result<Option<Row>> {
        loop {
            if let Some(group) = self.done.next() {
                return Ok(Some(group));
            }
            let Some(mut part) = self.parts.next(pager)? else {
                return Ok(None);
            };
            while let Some(row) = part.next(pager)? {
                self.add(pager, row)?;
            }
            self.finish_part()?;
        }
    }
}

/// Whether `DISTINCT` makes a difference, which it doesn't for the smallest and
/// largest value.
fn is_distinct(aggregate: &Aggregate<usize>) -> bool {
    aggregate.distinct
        && matches!(
            aggregate.function,
            Summary::Avg | Summary::Count | Summary::Sum
        )
}

/// What an aggregate has found in a group so far.
struct Total {
    /// How many values there were, without `NULL`s.
    count: i64,
    /// Is wider than the result, so that the order of the values doesn't decide
    /// whether they fit.
    sum: i128,
    /// The sum of values of type `REAL`, if they are of that type. It fails if it
    /// is ever too large, for which the order of the values can matter.
    real: Option<f64>,
    /// The same for `DECIMAL`, but the order makes no difference.
    decimal: Option<Box<Sum>>,
    /// The smallest or largest value, if that is wanted.
    extreme: Option<(Ordering, Value)>,
}

impl Total {
    fn new(aggregate: &Aggregate<usize>) -> Total {
        Total {
            count: 0,
            sum: 0,
            real: None,
            decimal: None,
            extreme: match aggregate.function {
                Summary::Min => Some((Ordering::Less, Value::Null)),
                Summary::Max => Some((Ordering::Greater, Value::Null)),
                Summary::Avg | Summary::Count | Summary::Sum => None,
            },
        }
    }

    /// Returns how much more memory this takes up now.
    fn add(&mut self, value: Value) -> usize {
        if value == Value::Null {
            return 0;
        }
        self.count += 1;
        match value {
            Value::Integer(number) => self.sum += i128::from(number),
            Value::Real(number) => *self.real.get_or_insert(0.0) += number,
            Value::Decimal(ref number) => match &mut self.decimal {
                Some(sum) => sum.add(number),
                None => self.decimal = Some(Box::new(Sum::new(number.clone()))),
            },
            _ => {}
        }
        if let Some((wanted, extreme)) = &mut self.extreme
            && (*extreme == Value::Null || value.sort_cmp(extreme) == *wanted)
        {
            let length = |value: &Value| match value {
                Value::Text(text) => text.len(),
                _ => 0,
            };
            let more = length(&value).saturating_sub(length(extreme));
            *extreme = value;
            return more;
        }
        0
    }

    fn finish(self, function: Summary) -> Result<Value> {
        let finish = |sum: Box<Sum>| {
            let error = || Error::Arithmetic(format!("a sum has more than {MAX_DIGITS} digits"));
            sum.finish().ok_or_else(error)
        };
        Ok(match (function, self.extreme) {
            (Summary::Count, _) => Value::Integer(self.count),
            (_, Some((_, extreme))) => extreme,
            _ if self.count == 0 => Value::Null,
            (Summary::Avg, _) => match (self.decimal, self.real) {
                (Some(sum), _) => number::mean(&Value::Decimal(finish(sum)?), self.count)?,
                (_, real) => {
                    let sum = real.unwrap_or(self.sum as f64);
                    number::mean(&Value::Real(sum), self.count)?
                }
            },
            _ if let Some(sum) = self.decimal => Value::Decimal(finish(sum)?),
            _ if let Some(sum) = self.real => number::real(sum, || "a SUM".into())?,
            _ => Value::Integer(i64::try_from(self.sum).map_err(|_| {
                Error::Arithmetic(format!("a SUM of {} is out of range", self.sum))
            })?),
        })
    }
}
