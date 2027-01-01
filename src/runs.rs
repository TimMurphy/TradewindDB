//! Rows that are kept in a temporary file, because they don't fit in memory.

use std::cmp::Ordering;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BinaryHeap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::error::{Error, Result};
use crate::query::Row;
use crate::storage::pager::Pager;
use crate::storage::row;
use crate::storage::temporary::Block;
use crate::value::Value;

/// How many bytes of a value are elsewhere in memory, about.
pub fn content_size(value: &Value) -> usize {
    row::content(value).map_or(0, |(_, content)| content.len())
}

/// How much memory a row takes up, about.
pub fn size(row: &[Value]) -> usize {
    size_of::<Row>() + size_of_val(row) + row.iter().map(content_size).sum::<usize>()
}

/// Rows in a file, in the order in which they were added.
#[derive(Default)]
pub struct Run {
    blocks: VecDeque<Block>,
    /// What wasn't enough for a block yet while writing, and what has been
    /// read but not used yet while reading.
    buffer: Vec<u8>,
    /// How much of the buffer has been used while reading.
    used: usize,
}

impl Run {
    /// Adds a row. Must not be called any more once reading has begun.
    pub fn push(&mut self, pager: &mut Pager, row: &[Value]) -> Result<()> {
        let bytes = row::encode(row)?;
        self.buffer.extend((bytes.len() as u64).to_le_bytes());
        self.buffer.extend(bytes);
        let size = pager.block_size();
        if self.buffer.len() >= size {
            let (blocks, rest) = self.buffer.split_at(self.buffer.len() / size * size);
            for block in blocks.chunks(size) {
                self.blocks.push_back(pager.write_block(block)?);
            }
            self.buffer = rest.to_vec();
        }
        Ok(())
    }

    /// Writes what is still in memory. To be called after the last row.
    pub fn finish(&mut self, pager: &mut Pager) -> Result<()> {
        if !self.buffer.is_empty() {
            self.blocks.push_back(pager.write_block(&self.buffer)?);
            self.buffer = Vec::new();
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.buffer.len() == self.used
    }

    /// Takes out the first row. The run has to be finished.
    pub fn next(&mut self, pager: &mut Pager) -> Result<Option<Row>> {
        if self.is_empty() {
            return Ok(None);
        }
        let mut length = [0; 8];
        length.copy_from_slice(self.take(pager, 8)?);
        let length = u64::from_le_bytes(length) as usize;
        row::decode(self.take(pager, length)?).map(Some)
    }

    fn take(&mut self, pager: &mut Pager, length: usize) -> Result<&[u8]> {
        if self.buffer.len() - self.used < length {
            self.buffer.drain(..self.used);
            self.used = 0;
        }
        while self.buffer.len() < self.used + length {
            let block = self.blocks.pop_front();
            let block = block.ok_or_else(|| Error::corrupt("a temporary file is too short"))?;
            pager.read_block(block, &mut self.buffer)?;
        }
        self.used += length;
        Ok(&self.buffer[self.used - length..self.used])
    }
}

/// Rows in the order in which they were added. They are in memory as long as they
/// fit.
#[derive(Default)]
pub struct Queue {
    /// The first rows, if they didn't.
    run: Run,
    rows: VecDeque<Row>,
    /// How much memory these take up.
    used: usize,
}

impl Queue {
    /// Must not be called any more once reading has begun.
    pub fn push(&mut self, pager: &mut Pager, row: Row) -> Result<()> {
        self.used += size(&row);
        self.rows.push_back(row);
        if self.used > pager.memory() {
            for row in self.rows.drain(..) {
                self.run.push(pager, &row)?;
            }
            self.used = 0;
        }
        Ok(())
    }

    /// To be called after the last row.
    pub fn finish(&mut self, pager: &mut Pager) -> Result<()> {
        self.run.finish(pager)
    }

    pub fn next(&mut self, pager: &mut Pager) -> Result<Option<Row>> {
        match self.run.next(pager)? {
            Some(row) => Ok(Some(row)),
            None => Ok(self.rows.pop_front()),
        }
    }
}

/// A column to sort by, and whether the order is turned around.
pub type SortKey = (usize, bool);

fn compare(order: &[SortKey], a: &Row, b: &Row) -> Ordering {
    for &(column, descending) in order {
        let ordering = a[column].sort_cmp(&b[column]);
        if ordering.is_ne() {
            return match descending {
                true => ordering.reverse(),
                false => ordering,
            };
        }
    }
    Ordering::Equal
}

/// Sorts any number of rows. Those that are the same in the order stay in the
/// order in which they were added.
#[derive(Default)]
pub struct Sorter {
    order: Arc<[SortKey]>,
    /// How many rows are needed at most.
    keep: usize,
    rows: Vec<Row>,
    /// How much memory these take up.
    used: usize,
    /// Sorted parts, from the first rows to the last.
    runs: Vec<Run>,
    /// The last rows of some of them, sorted, and how many rows each run has. In
    /// all, these are as many as are needed, as soon as there are enough. Only the
    /// columns to sort by have their values.
    ends: Vec<(Row, usize)>,
    /// Whether rows after the last of these aren't needed.
    has_enough: bool,
}

impl Sorter {
    pub fn new(order: Vec<SortKey>, keep: Option<u64>) -> Sorter {
        Sorter {
            order: order.into(),
            keep: keep.map_or(usize::MAX, |keep| {
                usize::try_from(keep).unwrap_or(usize::MAX)
            }),
            rows: Vec::new(),
            used: 0,
            runs: Vec::new(),
            ends: Vec::new(),
            has_enough: false,
        }
    }

    /// How many rows are needed, if that is limited.
    pub fn keep(&self) -> Option<usize> {
        (self.keep < usize::MAX).then_some(self.keep)
    }

    pub fn push(&mut self, pager: &mut Pager, row: Row) -> Result<()> {
        if self.has_enough
            && let Some((end, _)) = self.ends.last()
            && compare(&self.order, &row, end).is_ge()
        {
            return Ok(());
        }
        self.used += size(&row);
        self.rows.push(row);
        let mut most = pager.memory();
        // Doing this only once in a while makes it cheap for each row.
        let many = self.keep.saturating_mul(2).max(1000);
        if self.rows.len() > self.keep && (self.used > most || self.rows.len() >= many) {
            self.sort();
            self.used = self.rows.iter().map(|row| size(row)).sum();
            // If the rest took up nearly all of the memory, this would be done
            // again right away.
            most /= 2;
        }
        if self.used > most {
            self.write(pager)?;
        }
        Ok(())
    }

    /// Sorts the rows in memory, and drops those that can't be needed.
    fn sort(&mut self) {
        if !self.sort_by_whole_numbers() {
            self.rows.sort_by(|a, b| compare(&self.order, a, b));
        }
        self.rows.truncate(self.keep);
    }

    /// Sorts the rows by the numbers of the first column to sort by, if all of its values
    /// are whole numbers, and says whether it did. The numbers are next to each other in
    /// memory, and comparing them takes much less time than comparing rows. The other
    /// columns are only looked at for rows that have the same number.
    fn sort_by_whole_numbers(&mut self) -> bool {
        let Some((&(column, descending), rest)) = self.order.split_first() else {
            return false;
        };
        let mut keys = Vec::with_capacity(self.rows.len());
        for (place, row) in self.rows.iter().enumerate() {
            match row[column] {
                Value::Integer(number) => keys.push((number, place)),
                _ => return false,
            }
        }
        let rows = &self.rows;
        // The place is the last to decide, which keeps rows that are the same in the
        // order in which they were added.
        keys.sort_unstable_by(|a, b| {
            let ordering = match descending {
                true => b.0.cmp(&a.0),
                false => a.0.cmp(&b.0),
            };
            ordering
                .then_with(|| compare(rest, &rows[a.1], &rows[b.1]))
                .then(a.1.cmp(&b.1))
        });
        let sorted = keys
            .iter()
            .map(|&(_, place)| std::mem::take(&mut self.rows[place]));
        self.rows = sorted.collect();
        true
    }

    /// Finds out which rows aren't needed any more once those in memory have
    /// become a run.
    fn find_end(&mut self) {
        let Some(last) = self.rows.last().filter(|_| self.keep < usize::MAX) else {
            return;
        };
        let mut end = vec![Value::Null; last.len()];
        for &(column, _) in self.order.iter() {
            end[column].clone_from(&last[column]);
        }
        let order = &self.order;
        let place = self
            .ends
            .partition_point(|(other, _)| compare(order, other, &end).is_le());
        self.ends.insert(place, (end, self.rows.len()));
        let mut count = 0;
        let enough = self.ends.iter().position(|(_, rows)| {
            count += rows;
            count >= self.keep
        });
        if let Some(enough) = enough {
            self.ends.truncate(enough + 1);
            self.has_enough = true;
        }
    }

    /// Writes the rows in memory to a file.
    fn write(&mut self, pager: &mut Pager) -> Result<()> {
        self.sort();
        self.find_end();
        let mut run = Run::default();
        for row in std::mem::take(&mut self.rows) {
            run.push(pager, &row)?;
        }
        run.finish(pager)?;
        self.runs.push(run);
        self.used = 0;
        Ok(())
    }

    /// To be called after the last row.
    pub fn finish(mut self, pager: &mut Pager) -> Result<Sorted> {
        if self.runs.is_empty() {
            self.sort();
            return Ok(Sorted::InMemory(self.rows.into_iter()));
        }
        if !self.rows.is_empty() {
            self.write(pager)?;
        }
        // Each of the runs needs a block in memory while they are merged.
        let most = (pager.memory() / 2 / pager.block_size()).max(2);
        let mut runs = self.runs;
        while runs.len() > most {
            let mut merged = Vec::with_capacity(runs.len().div_ceil(most));
            let mut left = runs.into_iter();
            while left.len() > 0 {
                let part = left.by_ref().take(most).collect();
                let mut part = Merge::new(pager, part, &self.order)?;
                let mut run = Run::default();
                let mut count = 0;
                while count < self.keep
                    && let Some(row) = part.next(pager)?
                {
                    run.push(pager, &row)?;
                    count += 1;
                }
                run.finish(pager)?;
                merged.push(run);
            }
            runs = merged;
        }
        Merge::new(pager, runs, &self.order).map(Sorted::Merge)
    }
}

pub enum Sorted {
    InMemory(std::vec::IntoIter<Row>),
    Merge(Merge),
}

impl Sorted {
    pub fn next(&mut self, pager: &mut Pager) -> Result<Option<Row>> {
        match self {
            Sorted::InMemory(rows) => Ok(rows.next()),
            Sorted::Merge(merge) => merge.next(pager),
        }
    }
}

/// Makes one sorted sequence of several.
pub struct Merge {
    runs: Vec<Run>,
    /// The next row of each run that has one.
    heads: BinaryHeap<Head>,
}

impl Merge {
    fn new(pager: &mut Pager, mut runs: Vec<Run>, order: &Arc<[SortKey]>) -> Result<Merge> {
        let mut heads = BinaryHeap::with_capacity(runs.len());
        for (number, run) in runs.iter_mut().enumerate() {
            if let Some(row) = run.next(pager)? {
                let order = order.clone();
                heads.push(Head {
                    row,
                    run: number,
                    order,
                });
            }
        }
        Ok(Merge { runs, heads })
    }

    fn next(&mut self, pager: &mut Pager) -> Result<Option<Row>> {
        let Some(mut head) = self.heads.peek_mut() else {
            return Ok(None);
        };
        Ok(Some(match self.runs[head.run].next(pager)? {
            // The heap puts it in its place when `head` is dropped.
            Some(next) => std::mem::replace(&mut head.row, next),
            None => std::collections::binary_heap::PeekMut::pop(head).row,
        }))
    }
}

struct Head {
    row: Row,
    run: usize,
    order: Arc<[SortKey]>,
}

/// The largest is the one that comes first, because that is what the heap finds.
impl Ord for Head {
    fn cmp(&self, other: &Head) -> Ordering {
        compare(&self.order, &other.row, &self.row).then(other.run.cmp(&self.run))
    }
}

impl PartialOrd for Head {
    fn partial_cmp(&self, other: &Head) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Head {
    fn eq(&self, other: &Head) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Head {}

/// Into how many parts rows are divided that don't fit in memory.
const PARTS: u64 = 16;

/// Puts rows aside for which there is no space in a hash table, divided so that
/// those with the same key are together. Parts that still are too large are
/// divided again, in another way.
#[derive(Default)]
pub struct Parts {
    /// How often the rows that are now being added have been divided.
    level: u64,
    /// Where rows are added. Empty if there are none.
    open: Vec<Run>,
    /// Parts that haven't been used, and how often they have been divided.
    waiting: Vec<(u64, Run)>,
}

impl Parts {
    pub fn push(&mut self, pager: &mut Pager, key: &[Value], row: &[Value]) -> Result<()> {
        if self.open.is_empty() {
            self.open.resize_with(PARTS as usize, Run::default);
        }
        let mut hasher = DefaultHasher::new();
        (self.level, key).hash(&mut hasher);
        self.open[(hasher.finish() % PARTS) as usize].push(pager, row)
    }

    /// Whether rows have been added since the last part was taken.
    pub fn has_new(&self) -> bool {
        !self.open.is_empty()
    }

    /// The next part. What doesn't fit of it has to be added before this is
    /// called again.
    pub fn next(&mut self, pager: &mut Pager) -> Result<Option<Run>> {
        for mut run in std::mem::take(&mut self.open) {
            if !run.is_empty() {
                run.finish(pager)?;
                self.waiting.push((self.level + 1, run));
            }
        }
        Ok(self.waiting.pop().map(|(level, run)| {
            self.level = level;
            run
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;

    fn sorted(order: &[SortKey], keep: Option<u64>, rows: &[Row]) -> Vec<Row> {
        let mut pager = Pager::open(Box::new(SimDisk::new())).unwrap();
        let mut sorter = Sorter::new(order.to_vec(), keep);
        for row in rows {
            sorter.push(&mut pager, row.clone()).unwrap();
        }
        let mut rows = sorter.finish(&mut pager).unwrap();
        std::iter::from_fn(|| rows.next(&mut pager).unwrap()).collect()
    }

    /// Whole numbers in the first column are sorted in another way than the rest, with the
    /// same result: rows that are the same in the order stay as they were added.
    #[test]
    fn whole_numbers_are_sorted_like_anything_else() {
        let mut random = Random::new(1);
        for round in 0..40 {
            let count = random.below(3000) as i64;
            let mut rows: Vec<Row> = Vec::new();
            for place in 0..count {
                let first = Value::Integer(random.below(50) as i64 - 25);
                let second = match random.below(4) {
                    0 => Value::Null,
                    _ => Value::Integer(random.below(5) as i64),
                };
                rows.push(vec![first, second, Value::Integer(place)]);
            }
            let order = [(0, round % 2 == 1), (1, round % 4 > 1)];
            let keep = (round % 5 == 0).then_some(random.below(100));
            let found = sorted(&order, keep, &rows);
            // One that isn't a whole number makes it sort in the usual way.
            let mut others = rows.clone();
            others.push(vec![Value::Null, Value::Null, Value::Integer(count)]);
            let mut expected = sorted(&order, None, &others);
            expected.retain(|row| row[0] != Value::Null);
            expected.truncate(keep.map_or(usize::MAX, |keep| keep as usize));
            assert!(found == expected, "round {round}");
            let mut by_hand = rows;
            by_hand.sort_by(|a, b| compare(&order, a, b));
            by_hand.truncate(expected.len());
            assert!(found == by_hand, "round {round}");
        }
    }
}
