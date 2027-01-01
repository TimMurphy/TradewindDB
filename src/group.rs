//! Finds rows that are the same, and summarizes groups of them.

use std::cmp::Ordering;

use crate::decimal::{MAX_DIGITS, Sum};
use crate::error::{Error, Result};
use crate::expr::{self, Runner};
use crate::hash::{FastMap, FastSet};
use crate::nested;
use crate::number;
use crate::query::{Plan, Row, Source};
use crate::runs::{self, Parts, Run, size};
use crate::sql::ast::{Aggregate, Expr, Summary};
use crate::storage::pager::Pager;
use crate::value::Value;

/// What a hash table needs for an entry, about, other than its row.
pub const ENTRY: usize = 16;

/// Leaves out rows that were there before. `NULL`s count as the same.
#[derive(Default)]
pub struct Distinct {
    seen: FastSet<Row>,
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
            self.seen = FastSet::default();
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
    places: FastMap<Row, usize>,
    totals: Vec<Vec<Total>>,
    /// For each of them, where its first row was among all rows, if that is known.
    firsts: Vec<u64>,
    /// Whether any aggregate needs its values without duplicates.
    has_distinct: bool,
    /// Whether these are for a part of the rows, to be put together with others.
    is_part: bool,
    /// The keys of the last row.
    key: Row,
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
            has_distinct: aggregates.iter().any(is_distinct),
            is_part: false,
            key: Row::new(),
            firsts: Vec::new(),
            keys,
            aggregates,
            places: FastMap::default(),
            totals: Vec::new(),
            used: 0,
            parts: Parts::default(),
            distinct: Distinct::default(),
            done: Vec::new().into_iter(),
        };
        if groups.keys.is_empty() {
            groups.start(Vec::new(), 0);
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

    fn start(&mut self, keys: Row, first: u64) -> usize {
        self.used += size(&keys) + ENTRY + self.aggregates.len() * size_of::<Total>();
        self.places.insert(keys, self.totals.len());
        let totals = self.aggregates.iter().map(Total::new);
        self.totals.push(totals.collect());
        self.firsts.push(first);
        self.totals.len() - 1
    }

    /// Adds a row of the query.
    pub fn push(&mut self, source: &mut Source, row: &[Value]) -> Result<()> {
        let memory = source.pager.memory();
        if self.has_distinct || !self.push_quickly(source, row, memory, 0)? {
            return self.push_changed(source, row);
        }
        Ok(())
    }

    /// Whether this can summarize parts of a table by themselves, with
    /// [`Groups::push_quickly`], to put them together afterwards.
    pub fn can_be_divided(&self) -> bool {
        let operands = self.aggregates.iter().flat_map(|a| &a.operand);
        !self.has_distinct && !self.keys.iter().chain(operands).any(nested::has_subquery)
    }

    /// Other groups for the same rows, which have nothing yet.
    pub fn another(&self) -> Groups {
        let mut groups = Groups::new(self.keys.clone(), self.aggregates.clone());
        groups.is_part = true;
        groups
    }

    /// Adds a row of the query if no aggregate needs it to be changed first, and if it
    /// belongs to a group that is there already, or there is space for another. Otherwise
    /// returns `false`. `first` says where the row is among all of them, if it isn't the
    /// order of the calls that does.
    ///
    /// Nearly every row belongs to a group that is there already, and is added to it
    /// without being changed and copied first.
    pub fn push_quickly(
        &mut self,
        runner: &mut dyn Runner,
        row: &[Value],
        memory: usize,
        first: u64,
    ) -> Result<bool> {
        let mut key = std::mem::take(&mut self.key);
        key.clear();
        for expr in &self.keys {
            key.push(expr::evaluate(expr, row, runner)?);
        }
        let place = match self.keys.is_empty() {
            true => Some(0),
            false => self.places.get(&key[..]).copied(),
        };
        let place = match place {
            Some(place) => place,
            None if self.used > memory => {
                self.key = key;
                return Ok(false);
            }
            None => self.start(key.clone(), first),
        };
        self.key = key;
        let totals = &mut self.totals[place];
        for (aggregate, total) in self.aggregates.iter().zip(totals) {
            match &aggregate.operand {
                Some(operand) => self.used += total.add(expr::evaluate(operand, row, runner)?),
                None => total.count += 1,
            }
            // There is no use in going on with what can't be put together.
            if self.is_part && !total.can_merge(aggregate.function) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Adds what others have found of the same rows, each for a part of them. Returns
    /// `false`, and is left as it was, if their totals can't be put together.
    pub fn merge(&mut self, parts: Vec<Groups>) -> bool {
        let groups = parts.iter().flat_map(|part| part.totals.iter());
        let can_merge = |totals: &Vec<Total>| {
            let functions = self.aggregates.iter().map(|aggregate| aggregate.function);
            totals
                .iter()
                .zip(functions)
                .all(|(total, function)| total.can_merge(function))
        };
        if !self.totals.iter().chain(groups).all(can_merge) {
            return false;
        }
        // Each group with where its first row is, so that they end up in the order in
        // which one reader alone would have found them.
        let mut groups: Vec<(u64, Row, Vec<Total>)> = Vec::new();
        let mut places: FastMap<Row, usize> = FastMap::default();
        for mut part in parts {
            let mut keys = vec![Row::new(); part.totals.len()];
            for (key, place) in part.places.drain() {
                keys[place] = key;
            }
            let found = keys.into_iter().zip(part.totals).zip(part.firsts);
            for ((key, totals), first) in found {
                match places.get(&key) {
                    Some(&place) => {
                        let group = &mut groups[place];
                        group.0 = group.0.min(first);
                        for (total, other) in group.2.iter_mut().zip(totals) {
                            total.merge(other);
                        }
                    }
                    None => {
                        places.insert(key.clone(), groups.len());
                        groups.push((first, key, totals));
                    }
                }
            }
        }
        groups.sort_by_key(|group| group.0);
        for (first, key, totals) in groups {
            let place = match self.keys.is_empty() {
                true => Some(0),
                false => self.places.get(&key).copied(),
            };
            let place = place.unwrap_or_else(|| self.start(key, first));
            for (total, other) in self.totals[place].iter_mut().zip(totals) {
                self.used += total.merge(other);
            }
        }
        true
    }

    /// Adds a row of the query after changing it to what the groups need of it.
    fn push_changed(&mut self, source: &mut Source, row: &[Value]) -> Result<()> {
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
            None => self.start(row[..count].to_vec(), 0),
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
        self.firsts.clear();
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

    /// Whether [`Total::merge`] gives the same as adding all values to one total. Sums of
    /// `REAL` depend on the order, and those of `DECIMAL` are left to one reader. If only
    /// the number of values or the smallest or largest is wanted, their type doesn't matter.
    fn can_merge(&self, function: Summary) -> bool {
        let needs_sum = matches!(function, Summary::Avg | Summary::Sum);
        !needs_sum || self.real.is_none() && self.decimal.is_none()
    }

    /// Adds what another total has found. Returns how much more memory this takes up now.
    fn merge(&mut self, other: Total) -> usize {
        self.count += other.count;
        self.sum += other.sum;
        if let (Some((wanted, extreme)), Some((_, value))) = (&mut self.extreme, other.extreme)
            && value != Value::Null
            && (*extreme == Value::Null || value.sort_cmp(extreme) == *wanted)
        {
            let size = runs::content_size;
            let more = size(&value).saturating_sub(size(extreme));
            *extreme = value;
            return more;
        }
        0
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
            let size = runs::content_size;
            let more = size(&value).saturating_sub(size(extreme));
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
