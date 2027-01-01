//! Joins the rows so far, which are on the left, with those of another table.
//!
//! There are three ways to find the rows that fit together:
//!
//! - If an index fits the condition, the partners of each row are looked up.
//!   That is the fastest way for a few rows. How many there are isn't known, so
//!   this goes on until reading the whole table would have taken less time.
//! - If the condition has an `=` between both sides, the rows of one side go into
//!   a hash table. If neither side fits in memory, both are first divided by
//!   their hashes, into parts that can be joined by themselves.
//! - Otherwise, each row is compared with each row. As many from the left as fit
//!   in memory are taken at once, so that the table is read less often.

use std::hash::{BuildHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::Arc;

use crate::catalog::Table;
use crate::changes::{self, TableId};
use crate::error::Result;
use crate::expr::{self, ExprType, Runner};
use crate::group::Groups;
use crate::hash::FastState;
use crate::lookup;
use crate::nested;
use crate::number;
use crate::order::{all, can_fail};
use crate::parallel::{self, Joiner};
use crate::query::{Plan, Read, Row, Source, Step};
use crate::runs::{self, Run};
use crate::sql::ast::{CompareOp, Expr};
use crate::value::{DataType, Exact, Value};

/// Where the rows of a part of `FROM` come from.
pub enum Input {
    Table(Arc<Table>),
    /// A query, which can only be read once. Then there is `None` here.
    Query {
        step: Option<Box<dyn Step>>,
        /// About how many rows it has.
        rows: f64,
    },
}

/// Reads the first table. Its rows get space for the columns of all others,
/// which have `NULL` until they are joined.
pub struct Spread {
    pub input: Box<dyn Step>,
    /// The place of the table's first column.
    pub start: usize,
    /// The number of columns of all tables.
    pub width: usize,
    /// The last row of the table, whose memory is used again.
    pub row: Row,
}

impl Step for Spread {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        let Some(row) = self.input.next(source)? else {
            return Ok(None);
        };
        let mut wide = vec![Value::Null; self.width];
        for (place, value) in wide[self.start..].iter_mut().zip(row) {
            *place = value;
        }
        Ok(Some(wide))
    }

    fn next_into(&mut self, source: &mut Source, wide: &mut Row) -> Result<bool> {
        if !self.input.next_into(source, &mut self.row)? {
            return Ok(false);
        }
        if wide.len() != self.width {
            wide.clear();
            wide.resize(self.width, Value::Null);
        }
        let end = self.start + self.row.len();
        for (place, value) in wide.iter_mut().enumerate() {
            if (self.start..end).contains(&place) {
                // What was there goes back, to be written over by the next row.
                std::mem::swap(value, &mut self.row[place - self.start]);
            } else if !matches!(value, Value::Null) {
                *value = Value::Null;
            }
        }
        Ok(true)
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        self.input.explain(source, plan)
    }
}

/// The table on the right, and which of its rows are of interest at all.
pub struct Right {
    input: Input,
    filter: Option<Arc<Expr<usize>>>,
    /// The same as terms, as far as they can help to find rows.
    terms: Vec<Expr<usize>>,
    /// The places of its columns in the joined rows.
    columns: Range<usize>,
    /// Whether each of them is needed.
    used: Arc<[bool]>,
}

/// A term with more parts than this isn't used to look up rows, because that
/// takes time for each row on the left.
const LARGE_TERM: usize = 50;

fn is_small(expr: &Expr<usize>) -> bool {
    fn count(expr: &Expr<usize>) -> usize {
        let mut sum = 1;
        expr.for_each_child(&mut |child| sum += count(child));
        sum
    }
    count(expr) <= LARGE_TERM
}

impl Right {
    /// `filter` has terms that are only about the columns of the table.
    pub fn new(
        input: Input,
        filter: Vec<Expr<usize>>,
        columns: Range<usize>,
        used: Arc<[bool]>,
    ) -> Right {
        Right {
            input,
            terms: filter.iter().filter(|t| is_small(t)).cloned().collect(),
            filter: all(filter).map(Arc::new),
            columns,
            used,
        }
    }

    /// All rows. Can only be called once for a query.
    fn read(&mut self) -> RightRows {
        match &mut self.input {
            Input::Table(table) => {
                let (filter, used) = (self.filter.clone(), self.used.clone());
                RightRows::Table(Box::new(Read::filtered(table, filter, used)))
            }
            Input::Query { step, .. } => {
                RightRows::Query(step.take().expect("it is only read once"))
            }
        }
    }
}

/// What the rows have to fulfil.
struct Rules {
    right: Right,
    /// Is about the joined row.
    condition: Option<Expr<usize>>,
    /// Pairs of expressions that the condition demands to be equal: one for the
    /// joined row, of which only the left side is used, and one for the rows of
    /// the table.
    keys: Vec<(Expr<usize>, Expr<usize>)>,
    /// What to look up in an index, if one fits: a condition for the rows of the
    /// table, in which the columns of the left side still have to be replaced.
    probe: Option<Expr<Side>>,
    /// Whether rows on the left stay that have no partner.
    keep: bool,
}

/// A column of the joined row, or of the table on the right.
#[derive(Debug, Clone, PartialEq)]
enum Side {
    Left(usize),
    Right(usize),
}

impl Rules {
    /// Joins a row on the left with one on the right, if they fit together. The
    /// values are only lent to the left row at first, because most don't fit, and
    /// copying takes time.
    fn fit(&self, left: &mut Row, right: &mut Row, source: &mut Source) -> Result<Option<Row>> {
        let start = self.right.columns.start;
        let Some(condition) = &self.condition else {
            let mut row = left.clone();
            row[start..start + right.len()].clone_from_slice(right);
            return Ok(Some(row));
        };
        let places = start..start + right.len();
        left[places.clone()].swap_with_slice(right);
        let fits = expr::is_true(condition, left, source);
        let row = matches!(fits, Ok(true)).then(|| left.clone());
        left[places].swap_with_slice(right);
        fits?;
        Ok(row)
    }

    /// Like [`Rules::fit`], but puts the joined row into `joined`, whose memory it uses
    /// again, and returns whether the rows fit.
    fn fit_into(
        &self,
        left: &mut Row,
        right: &mut Row,
        source: &mut Source,
        joined: &mut Row,
    ) -> Result<bool> {
        let start = self.right.columns.start;
        let places = start..start + right.len();
        left[places.clone()].swap_with_slice(right);
        let fits = match &self.condition {
            Some(condition) => expr::is_true(condition, left, source),
            None => Ok(true),
        };
        if let Ok(true) = fits {
            joined.clone_from(left);
        }
        left[places].swap_with_slice(right);
        fits
    }

    /// The hash of a row's keys. Without one, it has no partner, because a key
    /// is `NULL`.
    fn hash(&self, is_left: bool, row: &[Value], runner: &mut dyn Runner) -> Result<Option<u64>> {
        let mut hasher = FastState.build_hasher();
        for (left, right) in &self.keys {
            let key = expr::value(if is_left { left } else { right }, row, runner)?;
            if *key == Value::Null {
                return Ok(None);
            }
            number::normalize(&key).hash(&mut hasher);
        }
        Ok(Some(hasher.finish()))
    }

    /// What to look up for a row on the left.
    fn probe(&self, row: &[Value]) -> Result<Option<Expr<usize>>> {
        let probe = self.probe.clone();
        probe.map(|probe| replace(probe, row)).transpose()
    }
}

/// Replaces the columns of the left side by their values.
fn replace(expr: Expr<Side>, row: &[Value]) -> Result<Expr<usize>> {
    if let Expr::Column(Side::Left(column)) = expr {
        return Ok(Expr::Literal(Exact(row[column].clone())));
    }
    expr.map_children(
        &mut |column| match column {
            Side::Right(column) => Ok(column),
            Side::Left(_) => unreachable!("these are replaced above"),
        },
        &mut |child| replace(child, row),
    )
}

/// Tells the columns of the two sides apart.
fn sides(expr: Expr<usize>, right: &std::ops::Range<usize>) -> Result<Expr<Side>> {
    expr.map_children(
        &mut |column| {
            Ok(match right.contains(&column) {
                true => Side::Right(column - right.start),
                false => Side::Left(column),
            })
        },
        &mut |child| sides(child, right),
    )
}

/// Whether an expression has columns of the left side, and of the right one.
fn sides_of(expr: &Expr<Side>) -> (bool, bool) {
    let mut found = match expr {
        Expr::Column(Side::Left(_)) => (true, false),
        Expr::Column(Side::Right(_)) => (false, true),
        _ => (false, false),
    };
    expr.for_each_child(&mut |child| {
        let (left, right) = sides_of(child);
        found = (found.0 || left, found.1 || right);
    });
    found
}

/// The two sides of a term that demands that they are equal, the left one first.
fn key(term: &Expr<Side>) -> Option<(&Expr<Side>, &Expr<Side>)> {
    let Expr::Compare(CompareOp::Eq, a, b) = term else {
        return None;
    };
    match (sides_of(a), sides_of(b)) {
        ((true, false), (false, true)) => Some((a, b)),
        ((false, true), (true, false)) => Some((b, a)),
        _ => None,
    }
}

/// For an expression about only one side, makes it one for the rows of that side.
fn one_side(expr: &Expr<Side>) -> Result<Expr<usize>> {
    expr.clone().map_children(
        &mut |column| match column {
            Side::Left(column) | Side::Right(column) => Ok(column),
        },
        &mut |child| one_side(&child),
    )
}

pub struct Join {
    rules: Rules,
    /// Values like those on the left, for finding out how this will work.
    sample: Row,
    state: State,
    /// Parts of both sides that still have to be joined.
    waiting: Vec<Start>,
}

/// Up to 64 joins are nested in each other, so what they have is on the heap, and
/// their functions are kept small, to take up little of the stack.
enum State {
    Lookup(Box<Lookup>),
    Start(Box<Start>),
    LeftInMemory(Box<LeftInMemory>),
    RightInMemory(Box<RightInMemory>),
    Done,
}

/// Rows of both sides of which nothing has been read yet.
struct Start {
    /// How often they have been divided.
    level: u32,
    left: LeftRows,
    right: RightRows,
}

impl Join {
    /// The rows on the left have space for the columns of the table. `terms` are
    /// about both sides. `types` has those of all columns.
    pub fn new(
        left: Box<dyn Step>,
        right: Right,
        terms: Vec<Expr<usize>>,
        keep: bool,
        types: &[ExprType],
        left_rows: Option<u64>,
    ) -> Result<Join> {
        let places = right.columns.clone();
        let (mut keys, mut probe) = (Vec::new(), Vec::new());
        for term in &right.terms {
            probe.push(sides(shift_back(term.clone(), places.start)?, &places)?);
        }
        for (place, term) in terms.iter().enumerate() {
            let small = is_small(term);
            let can_fail = can_fail(term);
            let term = sides(term.clone(), &places)?;
            // An error must not come up in a row that earlier terms rule out.
            if let Some((left, right)) = key(&term)
                && (place == 0 || !can_fail)
            {
                keys.push((one_side(left)?, one_side(right)?));
            }
            if small {
                probe.push(term);
            }
        }
        let sample = types.iter().map(|data_type| {
            // A NULL would mean that there is nothing to look for.
            nested::sample(data_type.or(Some(DataType::Integer)))
        });
        let mut join = Join {
            rules: Rules {
                right,
                condition: all(terms),
                keys,
                probe: (!probe.is_empty()).then_some(Expr::And(probe)),
                keep,
            },
            sample: sample.collect(),
            state: State::Done,
            waiting: Vec::new(),
        };
        join.state = match join.look_up_sample()? {
            Some(_) => State::Lookup(Box::new(Lookup::new(left, left_rows))),
            None => {
                join.rules.probe = None;
                State::start(&mut join.rules, LeftRows::new(left))
            }
        };
        Ok(join)
    }

    /// How rows are looked up, if an index helps for each row on the left.
    fn look_up_sample(&self) -> Result<Option<Read>> {
        // Rows that only this transaction can see aren't in an index.
        let Input::Table(table) = &self.rules.right.input else {
            return Ok(None);
        };
        let TableId::Stored(_) = table.id else {
            return Ok(None);
        };
        let probe = self.rules.probe(&self.sample)?;
        let lookups = probe.and_then(|probe| lookup::find(table, &probe));
        // An index that helps without the left side doesn't lead to partners.
        let alone = self.rules.right.filter.as_deref();
        let alone = alone.and_then(|filter| lookup::find(table, filter));
        let filter = self.rules.right.filter.clone();
        Ok((lookups.is_some() && lookups != alone)
            .then(|| Read::with_lookups(table, filter, self.rules.right.used.clone(), lookups)))
    }
}

/// The opposite of taking away the place of a table's first column.
fn shift_back(expr: Expr<usize>, start: usize) -> Result<Expr<usize>> {
    expr.map_children(&mut |column| Ok(column + start), &mut |child| {
        shift_back(child, start)
    })
}

impl State {
    fn start(rules: &mut Rules, left: LeftRows) -> State {
        let right = rules.right.read();
        State::Start(Box::new(Start {
            level: 0,
            left,
            right,
        }))
    }
}

impl Step for Join {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        let mut row = Row::new();
        Ok(self.next_into(source, &mut row)?.then_some(row))
    }

    fn next_into(&mut self, source: &mut Source, joined: &mut Row) -> Result<bool> {
        loop {
            let row = match &mut self.state {
                State::Lookup(lookup) => lookup.next(source, &self.rules)?,
                State::Start(_) => None,
                State::LeftInMemory(state) => state.next(source, &self.rules)?,
                State::RightInMemory(state) => {
                    if state.next_into(source, &self.rules, joined)? {
                        return Ok(true);
                    }
                    None
                }
                State::Done => return Ok(false),
            };
            if let Some(row) = row {
                *joined = row;
                return Ok(true);
            }
            self.go_on(source)?;
        }
    }

    fn summarize(&mut self, source: &mut Source, groups: &mut Groups) -> Result<()> {
        loop {
            match &mut self.state {
                // These are few rows.
                State::Lookup(lookup) => {
                    while let Some(row) = lookup.next(source, &self.rules)? {
                        groups.push(source, &row)?;
                    }
                }
                State::Start(_) => {}
                State::LeftInMemory(state) => {
                    if state.summarize(source, &self.rules, groups)? {
                        self.state = State::Done;
                    }
                    return Ok(());
                }
                State::RightInMemory(_) | State::Done => return Ok(()),
            }
            self.go_on(source)?;
        }
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        let Rules { keep, .. } = self.rules;
        let has_condition = self.rules.condition.is_some();
        let keeping = if keep {
            ", and keep the rest of the first"
        } else {
            ""
        };
        let how = match (&self.state, self.rules.keys.is_empty()) {
            (State::Lookup(_), true) => {
                "find what fits to each row, or, if that takes too long, compare each row with each row"
            }
            (State::Lookup(_), false) => {
                "find what fits to each row, or, if that takes too long, use a hash table"
            }
            (_, false) => "join with a hash table",
            (_, true) if !has_condition => "join each row with each row",
            (_, true) => "compare each row with each row, and join those that fit",
        };
        plan.add(format_args!("{how}{keeping}"));
        let left = match &self.state {
            State::Lookup(lookup) => lookup.left.as_ref(),
            State::Start(start) => start.left.rest.as_ref(),
            _ => None,
        };
        if let Some(left) = left {
            plan.branch(|plan| left.explain(source, plan))?;
        }
        nested::explain(&self.rules.condition, source, plan)?;
        match &self.state {
            State::Lookup(_) => match self.look_up_sample()? {
                Some(read) => read.explain(source, plan),
                None => Ok(()),
            },
            State::Start(start) => match &start.right {
                RightRows::Table(read) => read.explain(source, plan),
                RightRows::Query(step) => step.explain(source, plan),
                RightRows::Run(_) => Ok(()),
            },
            _ => Ok(()),
        }
    }
}

/// How many rows could be read one after the other in the time that it takes to
/// look something up in an index, and to get one row through it.
const LOOKUP: u64 = 8;
const LOOKED_UP_ROW: u64 = 8;

/// Looks up the partners of each row.
struct Lookup {
    /// `None` at the end.
    left: Option<Box<dyn Step>>,
    /// The row whose partners are being read, and whether it has had any.
    current: Option<(Row, bool, Read)>,
    /// How many rows the table has, once that has been estimated.
    size: Option<u64>,
    /// How many rows could have been read in the time that this took.
    work: u64,
    /// For how many rows partners have been looked up.
    count: u64,
    /// About how many rows there are on the left, if that is known.
    left_rows: Option<u64>,
}

/// After so many rows, what they took is taken for what the others will take.
const ENOUGH_ROWS: u64 = 3;

impl Lookup {
    fn new(left: Box<dyn Step>, left_rows: Option<u64>) -> Lookup {
        Lookup {
            left: Some(left),
            current: None,
            size: None,
            work: 0,
            count: 0,
            left_rows,
        }
    }

    /// Whether it is better to read the whole table for the rest of the rows.
    fn is_slow(&self, size: u64, rules: &Rules) -> bool {
        if !rules.keys.is_empty() {
            // If it is known how many rows are still to come, there is no need to go on
            // until this has taken as long as the other way. It has to look twice as bad,
            // because the number can be wrong by that much.
            let all = match self.left_rows {
                Some(rows) if self.count >= ENOUGH_ROWS => {
                    (self.work / self.count).saturating_mul(rows)
                }
                _ => 0,
            };
            return self.work > size || all / 2 > size;
        }
        // Without a hash table, each row would have to be compared with the whole
        // table, which takes about a quarter of the time that reading it does. A
        // single row that fits to most of the table doesn't decide that.
        self.work / LOOKED_UP_ROW > size && self.work / self.count > size / 4
    }

    /// Returns `None` at the end, and also when this is slow. Then `left` has the
    /// other rows.
    fn next(&mut self, source: &mut Source, rules: &Rules) -> Result<Option<Row>> {
        let Input::Table(table) = &rules.right.input else {
            unreachable!("only tables have indexes")
        };
        loop {
            if let Some((left, has_partner, read)) = &mut self.current {
                while let Some(mut right) = read.next(source)? {
                    if let Some(row) = rules.fit(left, &mut right, source)? {
                        *has_partner = true;
                        return Ok(Some(row));
                    }
                }
                self.work += LOOKED_UP_ROW * read.count();
                self.count += 1;
                if let Some((row, false, _)) = self.current.take()
                    && rules.keep
                {
                    return Ok(Some(row));
                }
            }
            let size = match self.size {
                Some(size) => size,
                None => *self.size.insert(changes::estimate_rows(source, table)?),
            };
            if self.is_slow(size, rules) {
                return Ok(None);
            }
            let Some(left) = &mut self.left else {
                return Ok(None);
            };
            let Some(row) = left.next(source)? else {
                self.left = None;
                return Ok(None);
            };
            if let Some(probe) = rules.probe(&row)? {
                let lookups = lookup::find(table, &probe);
                let ranges = lookups.iter().flatten().map(|lookup| lookup.ranges.len());
                self.work += LOOKUP * (1 + ranges.sum::<usize>() as u64);
                let read = Read::with_lookups(
                    table,
                    rules.right.filter.clone(),
                    rules.right.used.clone(),
                    lookups,
                );
                self.current = Some((row, false, read));
            }
        }
    }
}

/// Where the rows on the left come from.
struct LeftRows {
    /// Rows that have been read already, and come first.
    first: std::vec::IntoIter<Row>,
    /// `None` at the end.
    rest: Option<Box<dyn Step>>,
    run: Run,
}

impl LeftRows {
    fn new(step: Box<dyn Step>) -> LeftRows {
        LeftRows {
            first: Vec::new().into_iter(),
            rest: Some(step),
            run: Run::default(),
        }
    }

    fn of_run(run: Run) -> LeftRows {
        LeftRows {
            first: Vec::new().into_iter(),
            rest: None,
            run,
        }
    }

    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        let mut row = Row::new();
        Ok(self.next_into(source, &mut row)?.then_some(row))
    }

    /// Puts the next row into `row`, whose memory it uses again if it can.
    fn next_into(&mut self, source: &mut Source, row: &mut Row) -> Result<bool> {
        if let Some(first) = self.first.next() {
            *row = first;
            return Ok(true);
        }
        if let Some(rest) = &mut self.rest {
            if rest.next_into(source, row)? {
                return Ok(true);
            }
            self.rest = None;
        }
        Ok(match self.run.next(source.pager)? {
            Some(next) => {
                *row = next;
                true
            }
            None => false,
        })
    }
}

/// Where the rows on the right come from.
enum RightRows {
    Table(Box<Read>),
    Query(Box<dyn Step>),
    Run(Run),
}

impl RightRows {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        match self {
            RightRows::Table(read) => read.next(source),
            RightRows::Query(step) => step.next(source),
            RightRows::Run(run) => run.next(source.pager),
        }
    }
}

/// Stands for no row.
const NONE: usize = usize::MAX;

/// A table on the right counts as small if it fits in half of the memory even with rows of
/// this many bytes.
const SMALL_ROW: usize = 1024;

/// Rows in memory, which can be found by the hashes of their keys.
#[derive(Default)]
struct Block {
    rows: Vec<BlockRow>,
    /// For the lowest bits of a hash, the first row that has them. Their number
    /// is a power of two.
    heads: Vec<usize>,
}

struct BlockRow {
    row: Row,
    hash: Option<u64>,
    has_partner: bool,
    /// The next row whose hash has the same lowest bits.
    next: usize,
}

impl Block {
    /// Takes as many rows as fit in memory, but at least one if there is any.
    /// Returns whether these were all. Rows that can't have a partner are left
    /// out, unless they are needed.
    fn read(
        source: &mut Source,
        rules: &Rules,
        is_left: bool,
        next: &mut dyn FnMut(&mut Source) -> Result<Option<Row>>,
    ) -> Result<(Block, bool)> {
        // The rows of both sides can be in memory for a moment.
        let memory = source.pager.memory() / 2;
        let mut rows = Vec::new();
        let mut used = 0;
        let is_all = loop {
            if used > memory {
                break false;
            }
            let Some(row) = next(source)? else {
                break true;
            };
            let hash = rules.hash(is_left, &row, source)?;
            if hash.is_some() || is_left && rules.keep {
                used += runs::size(&row) + size_of::<BlockRow>();
                rows.push(BlockRow {
                    row,
                    hash,
                    has_partner: false,
                    next: NONE,
                });
            }
        };
        let heads = vec![NONE; rows.len().next_power_of_two()];
        let mut block = Block { rows, heads };
        // From the last one, so that they are found in their order.
        for place in (0..block.rows.len()).rev() {
            if let Some(hash) = block.rows[place].hash {
                let head = hash as usize & (block.heads.len() - 1);
                block.rows[place].next = std::mem::replace(&mut block.heads[head], place);
            }
        }
        Ok((block, is_all))
    }

    fn into_rows(self) -> impl Iterator<Item = Row> {
        self.rows.into_iter().map(|row| row.row)
    }

    /// The first row at or after the one at `place` in its chain with this hash.
    fn find_from(&self, mut place: usize, hash: u64) -> usize {
        while place != NONE && self.rows[place].hash != Some(hash) {
            place = self.rows[place].next;
        }
        place
    }

    /// The first row with this hash.
    fn first(&self, hash: Option<u64>) -> usize {
        match hash {
            Some(hash) => self.find_from(self.heads[hash as usize & (self.heads.len() - 1)], hash),
            None => NONE,
        }
    }

    /// The next row with the same hash.
    fn after(&self, place: usize) -> usize {
        match self.rows[place].hash {
            Some(hash) => self.find_from(self.rows[place].next, hash),
            None => NONE,
        }
    }
}

/// Goes through the right side, with rows of the left side in memory. Without
/// keys, all of them have the same hash.
struct LeftInMemory {
    block: Block,
    right: RightRows,
    /// The row of the right side whose partners are being looked for, and the
    /// place of the next row that could be one.
    current: Row,
    place: usize,
    /// Whether the right side has been read.
    done: bool,
    /// The rows on the left for which there was no space.
    rest: Option<LeftRows>,
    /// If there are such rows, those on the right that have been read, unless
    /// they are in a table.
    copy: Run,
}

impl LeftInMemory {
    fn new(block: Block, right: RightRows, rest: Option<LeftRows>) -> LeftInMemory {
        LeftInMemory {
            block,
            right,
            current: Row::new(),
            place: NONE,
            done: false,
            rest,
            copy: Run::default(),
        }
    }

    fn next(&mut self, source: &mut Source, rules: &Rules) -> Result<Option<Row>> {
        loop {
            while self.place != NONE && !self.done {
                let place = self.place;
                self.place = self.block.after(place);
                let left = &mut self.block.rows[place];
                if let Some(row) = rules.fit(&mut left.row, &mut self.current, source)? {
                    left.has_partner = true;
                    return Ok(Some(row));
                }
            }
            if !self.done {
                source.pager.interrupter().check()?;
                let right = match self.block.rows.is_empty() {
                    true => None,
                    false => self.right.next(source)?,
                };
                match right {
                    Some(row) => {
                        if self.rest.is_some() && !matches!(self.right, RightRows::Table(_)) {
                            self.copy.push(source.pager, &row)?;
                        }
                        self.place = self.block.first(rules.hash(false, &row, source)?);
                        self.current = row;
                    }
                    None => {
                        self.done = true;
                        self.place = 0;
                    }
                }
                continue;
            }
            if rules.keep {
                while let Some(left) = self.block.rows.get_mut(self.place) {
                    self.place += 1;
                    if !left.has_partner {
                        return Ok(Some(std::mem::take(&mut left.row)));
                    }
                }
            }
            if !self.read_block(source, rules)? {
                return Ok(None);
            }
        }
    }

    /// Adds all joined rows to `groups` with several threads, if nothing has been read of
    /// the right side yet, and all of this fits what they can do. Returns whether it did.
    fn summarize(
        &mut self,
        source: &mut Source,
        rules: &Rules,
        groups: &mut Groups,
    ) -> Result<bool> {
        let RightRows::Table(read) = &self.right else {
            return Ok(false);
        };
        let condition = rules.condition.iter();
        let keys = rules.keys.iter().map(|(_, right)| right);
        let is_new = self.place == NONE && !self.done && self.rest.is_none();
        // Without rows on the left, nothing is read of the right side at all.
        if !is_new
            || self.block.rows.is_empty()
            || rules.keep
            || condition.chain(keys).any(nested::has_subquery)
        {
            return Ok(false);
        }
        let Some(table) = read.whole_table(source) else {
            return Ok(false);
        };
        let probe = Probe {
            block: &self.block,
            rules,
        };
        parallel::summarize(source.pager, &table, groups, Some(&probe))
    }

    /// Takes the next rows on the left, and starts again with the right side.
    /// Returns whether there were any rows left.
    fn read_block(&mut self, source: &mut Source, rules: &Rules) -> Result<bool> {
        self.block = Block::default();
        let Some(mut rest) = self.rest.take() else {
            return Ok(false);
        };
        let (block, is_all) = Block::read(source, rules, true, &mut |s| rest.next(s))?;
        let right = match self.right {
            RightRows::Table(_) => match &rules.right.input {
                Input::Table(table) => {
                    let filter = rules.right.filter.clone();
                    let used = rules.right.used.clone();
                    RightRows::Table(Box::new(Read::filtered(table, filter, used)))
                }
                Input::Query { .. } => unreachable!("this is a table"),
            },
            RightRows::Query(_) | RightRows::Run(_) => {
                let mut copy = std::mem::take(&mut self.copy);
                copy.finish(source.pager)?;
                RightRows::Run(copy)
            }
        };
        *self = LeftInMemory::new(block, right, (!is_all).then_some(rest));
        Ok(true)
    }
}

/// Finds the rows in memory that fit to one of the right side, for several threads at once.
struct Probe<'j> {
    block: &'j Block,
    rules: &'j Rules,
}

impl Joiner for Probe<'_> {
    fn join(
        &self,
        right: &[Value],
        joined: &mut Row,
        add: &mut dyn FnMut(&[Value]) -> Option<()>,
    ) -> Option<()> {
        let start = self.rules.right.columns.start;
        let mut place = self
            .block
            .first(self.rules.hash(false, right, &mut ()).ok()?);
        while place != NONE {
            joined.clone_from(&self.block.rows[place].row);
            joined[start..start + right.len()].clone_from_slice(right);
            let fits = match &self.rules.condition {
                Some(condition) => expr::is_true(condition, joined, &mut ()).ok()?,
                None => true,
            };
            if fits {
                add(joined)?;
            }
            place = self.block.after(place);
        }
        Some(())
    }
}

/// Goes through the left side, with all rows of the right side in memory.
struct RightInMemory {
    block: Block,
    left: LeftRows,
    /// The row of the left side whose partners are being looked for, and whether
    /// it has had any.
    current: Option<(Row, bool)>,
    /// The place of the next row that could be one.
    place: usize,
}

impl RightInMemory {
    /// Puts the next joined row into `joined`, and returns whether there was one.
    fn next_into(&mut self, source: &mut Source, rules: &Rules, joined: &mut Row) -> Result<bool> {
        loop {
            if let Some((left, has_partner)) = &mut self.current {
                while self.place != NONE {
                    let place = self.place;
                    self.place = self.block.after(place);
                    let right = &mut self.block.rows[place].row;
                    if rules.fit_into(left, right, source, joined)? {
                        *has_partner = true;
                        return Ok(true);
                    }
                }
            }
            // The memory of the last row is used again.
            let mut left = match self.current.take() {
                Some((row, false)) if rules.keep => {
                    *joined = row;
                    return Ok(true);
                }
                Some((row, _)) => row,
                None => Row::new(),
            };
            source.pager.interrupter().check()?;
            if !self.left.next_into(source, &mut left)? {
                return Ok(false);
            }
            self.place = self.block.first(rules.hash(true, &left, source)?);
            self.current = Some((left, false));
        }
    }
}

/// Into how many parts both sides are divided if neither fits in memory. This
/// takes [`PART_BITS`] bits of a hash, and can be done [`MAX_LEVEL`] times.
const PARTS: usize = 1 << PART_BITS;
const PART_BITS: u32 = 4;

/// Rows that are still too many after this probably have the same key, so that
/// dividing them doesn't help.
const MAX_LEVEL: u32 = 4;

/// The part for a hash, by its highest bits that haven't been used for that yet.
fn part(hash: u64, level: u32) -> usize {
    (hash >> (u64::BITS - PART_BITS * (level + 1))) as usize % PARTS
}

impl Join {
    /// Changes to the next state when there are no more rows in this one.
    fn go_on(&mut self, source: &mut Source) -> Result<()> {
        let rules = &mut self.rules;
        self.state = match std::mem::replace(&mut self.state, State::Done) {
            State::Start(start) => start.read_left(source, rules, &mut self.waiting)?,
            State::Lookup(mut lookup) if lookup.left.is_some() => {
                let left = lookup.left.take().expect("this has just been checked");
                State::start(rules, LeftRows::new(left))
            }
            _ => State::Done,
        };
        if let State::Done = self.state
            && let Some(start) = self.waiting.pop()
        {
            self.state = State::Start(Box::new(start));
        }
        Ok(())
    }
}

/// Decides which side to keep in memory, and divides both if neither fits.
impl Start {
    fn read_left(
        mut self,
        source: &mut Source,
        rules: &Rules,
        waiting: &mut Vec<Start>,
    ) -> Result<State> {
        if let Some(state) = self.try_small_right(source, rules)? {
            return Ok(state);
        }
        let left = &mut self.left;
        let (block, is_all) = Block::read(source, rules, true, &mut |s| left.next(s))?;
        if is_all || rules.keys.is_empty() || self.level == MAX_LEVEL {
            return Ok(self.keep_left(block, is_all));
        }
        let first: Vec<Row> = block.into_rows().collect();
        self.left.first = first.into_iter();
        self.read_right(source, rules, waiting)
    }

    /// Keeps the right side in memory without looking at the left one first, if it is a
    /// table that seems to be small. Then it is certain to fit, and the left side, which
    /// can be large, doesn't have to be read into memory first to find that out.
    fn try_small_right(&mut self, source: &mut Source, rules: &Rules) -> Result<Option<State>> {
        let (RightRows::Table(_), Input::Table(table)) = (&self.right, &rules.right.input) else {
            return Ok(None);
        };
        let most = (source.pager.memory() / 2 / SMALL_ROW) as u64;
        if self.level > 0 || rules.keys.is_empty() || changes::estimate_rows(source, table)? > most
        {
            return Ok(None);
        }
        let right = &mut self.right;
        let (block, is_all) = Block::read(source, rules, false, &mut |s| right.next(s))?;
        if !is_all {
            // It was larger than it seemed, and is read again from the start.
            let (filter, used) = (rules.right.filter.clone(), rules.right.used.clone());
            self.right = RightRows::Table(Box::new(Read::filtered(table, filter, used)));
            return Ok(None);
        }
        let left = std::mem::replace(&mut self.left, LeftRows::of_run(Run::default()));
        Ok(Some(State::RightInMemory(Box::new(RightInMemory {
            block,
            left,
            current: None,
            place: NONE,
        }))))
    }

    fn keep_left(self, block: Block, is_all: bool) -> State {
        let rest = (!is_all).then_some(self.left);
        State::LeftInMemory(Box::new(LeftInMemory::new(block, self.right, rest)))
    }

    fn read_right(
        mut self,
        source: &mut Source,
        rules: &Rules,
        waiting: &mut Vec<Start>,
    ) -> Result<State> {
        let right = &mut self.right;
        let (block, is_all) = Block::read(source, rules, false, &mut |s| right.next(s))?;
        if !is_all {
            return self.divide(source, rules, block, waiting);
        }
        Ok(State::RightInMemory(Box::new(RightInMemory {
            block,
            left: self.left,
            current: None,
            place: NONE,
        })))
    }

    /// `block` has the first rows of the right side.
    fn divide(
        mut self,
        source: &mut Source,
        rules: &Rules,
        block: Block,
        waiting: &mut Vec<Start>,
    ) -> Result<State> {
        let level = self.level;
        let new = || -> Vec<Run> { (0..PARTS).map(|_| Run::default()).collect() };
        let (mut lefts, mut rights) = (new(), new());
        for BlockRow { row, hash, .. } in block.rows {
            if let Some(hash) = hash {
                rights[part(hash, level)].push(source.pager, &row)?;
            }
        }
        while let Some(row) = self.right.next(source)? {
            if let Some(hash) = rules.hash(false, &row, source)? {
                rights[part(hash, level)].push(source.pager, &row)?;
            }
        }
        while let Some(row) = self.left.next(source)? {
            match rules.hash(true, &row, source)? {
                Some(hash) => lefts[part(hash, level)].push(source.pager, &row)?,
                // It has no partner anywhere.
                None if rules.keep => lefts[0].push(source.pager, &row)?,
                None => {}
            }
        }
        for (mut left, mut right) in lefts.into_iter().zip(rights) {
            if !left.is_empty() && (rules.keep || !right.is_empty()) {
                left.finish(source.pager)?;
                right.finish(source.pager)?;
                waiting.push(Start {
                    level: level + 1,
                    left: LeftRows::of_run(left),
                    right: RightRows::Run(right),
                });
            }
        }
        Ok(State::Done)
    }
}
