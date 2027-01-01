//! Goes through a whole database to find damage.

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::hash::{BuildHasher, RandomState};
use std::mem::discriminant;

use crate::catalog::{self, Build, Catalog, Index, Table};
use crate::error::{Error, Result};
use crate::sql::quoted;
use crate::storage::btree::{self, Cursor};
use crate::storage::check::Pages;
use crate::storage::large::{self, Piece, Values};
use crate::storage::pager::Pager;
use crate::storage::row;
use crate::value::Value;

/// How many problems to describe.
const MOST: usize = 100;

/// Something wrong that [`Database::check`](crate::Database::check) has found.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Problem {
    /// The table that has it, if it is part of one.
    pub table: Option<String>,
    /// The index that has it. This is `None` if it is the table itself, or an index
    /// without a name, which belongs to a `PRIMARY KEY` or `UNIQUE`.
    pub index: Option<String>,
    /// Describes it, and where it is.
    pub message: String,
    /// Whether this is only about pages that can't be used any more. They take up space,
    /// but nothing that is in the database is damaged. Repairing an index can leave some.
    pub is_harmless: bool,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Entries of a tree, without keeping them. Two of these are the same if they stand
/// for the same entries, in any order. That they are by chance is as good as
/// impossible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Sum {
    count: u64,
    hashes: u64,
}

impl Sum {
    fn add(&mut self, hash: u64) {
        self.count += 1;
        self.hashes = self.hashes.wrapping_add(hash);
    }
}

/// What has been found so far.
#[derive(Default)]
pub struct Problems(RefCell<Vec<Problem>>);

impl Problems {
    pub fn add(&self, table: Option<&Table>, index: Option<&Index>, message: String) {
        let mut problems = self.0.borrow_mut();
        if problems.len() > MOST {
            return;
        }
        let message = match (table, index) {
            _ if problems.len() == MOST => "there are more problems".into(),
            (Some(table), Some(index)) => format!("{}: {message}", describe(table, index)),
            (Some(table), None) => format!("table '{}': {message}", table.name),
            _ => message,
        };
        problems.push(Problem {
            table: table.map(|table| table.name.clone()),
            index: index.and_then(|index| index.name.clone()),
            message,
            is_harmless: false,
        });
    }

    pub fn into_inner(self) -> Vec<Problem> {
        self.0.into_inner()
    }
}

/// What a message calls an index.
fn describe(table: &Table, index: &Index) -> String {
    match &index.name {
        Some(name) => format!("index '{name}' of table '{}'", table.name),
        None if index.primary => format!("the primary key of table '{}'", table.name),
        None => format!(
            "UNIQUE ({}) of table '{}'",
            table.names_of(&index.columns),
            table.name
        ),
    }
}

/// Returns what was read, or reports that it couldn't be and returns `None`.
pub fn or_report<T>(result: Result<T>, report: &dyn Fn(String)) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Error::Corrupt(message)) => {
            report(message);
            Ok(None)
        }
        Err(e @ Error::Io(_)) => {
            report(e.to_string());
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The rows of a table as [`check_rows`] found them.
struct Found {
    /// Whether all could be read.
    is_whole: bool,
    count: u64,
    /// What each of the indexes should have.
    entries: Vec<Sum>,
    /// What the tree for large values should have.
    values: Sum,
}

/// Checks everything in the snapshot that the pager has, which has this catalog.
pub fn check(pager: &mut Pager, catalog: &Catalog) -> Result<Vec<Problem>> {
    // What is on the disk is of interest.
    pager.forget_cache();
    let (mut pages, problems) = (Pages::default(), Problems::default());
    let hasher = RandomState::new();
    let header = pager.check_header();
    or_report(header, &|message| problems.add(None, None, message))?;
    let root = pager.catalog_root();
    let report = |message| problems.add(None, None, format!("the catalog: {message}"));
    pages.walk::<u64>(pager, root, &report, &mut |_, _, _| Ok(()))?;
    let mut tables: Vec<_> = catalog.tables().collect();
    tables.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    for table in tables {
        let found = check_rows(pager, &mut pages, table, &problems, &hasher)?;
        if table.values != 0 {
            check_values(pager, &mut pages, table, &found, &problems, &hasher)?;
        }
        for place in 0..table.indexes.len() {
            check_index(pager, &mut pages, table, place, &found, &problems, &hasher)?;
        }
    }
    let lost = pages.finish(pager, &|message| problems.add(None, None, message))?;
    let mut problems = problems.into_inner();
    if let Some((count, first)) = lost {
        problems.push(Problem {
            table: None,
            index: None,
            message: match count {
                1 => format!("page {first} is neither in use nor free"),
                _ => format!("{count} pages are neither in use nor free, the first is {first}"),
            },
            is_harmless: true,
        });
    }
    Ok(problems)
}

/// Reads a whole row, with its large values.
pub fn read_row(
    pager: &mut Pager,
    table: &Table,
    cell: &[u8],
    values: &mut Sum,
    hasher: &RandomState,
) -> Result<Vec<Value>> {
    let large = Values {
        root: table.values,
        pending: None,
    };
    let bytes = large.row(pager, Cow::Borrowed(cell))?;
    for reference in row::references(&bytes)?
        .iter()
        .chain(&row::moved_row(cell)?)
    {
        let length = u64::from(reference.size.stored());
        values.add(hasher.hash_one((reference.number, length)));
    }
    let all = vec![true; table.columns.len()];
    let mut row = large.decode(pager, &bytes, &all)?;
    table.complete(&mut row, &all)?;
    if row.len() > table.columns.len() {
        return Err(Error::corrupt("it has too many columns"));
    }
    for (value, column) in row.iter().zip(&table.columns) {
        let problem = match value.data_type() {
            _ if column.is_dropped() => continue,
            None if column.not_null => "no value",
            Some(found) if discriminant(&found) != discriminant(&column.data_type) => {
                "a value of another type"
            }
            _ => continue,
        };
        return Err(Error::corrupt(format!(
            "column '{}' has {problem}",
            column.name
        )));
    }
    Ok(row)
}

fn check_rows(
    pager: &mut Pager,
    pages: &mut Pages,
    table: &Table,
    problems: &Problems,
    hasher: &RandomState,
) -> Result<Found> {
    let report = |message| problems.add(Some(table), None, message);
    let identity = match table.identity() {
        // This reads the catalog again, which can be damaged by now.
        Some(column) => {
            let last = or_report(catalog::read_last_number(pager, table), &report)?;
            last.map(|last| (column, last))
        }
        None => None,
    };
    let mut found = Found {
        is_whole: true,
        count: 0,
        entries: vec![Sum::default(); table.indexes.len()],
        values: Sum::default(),
    };
    let mut visit = |pager: &mut Pager, id: u64, cell: &[u8]| {
        let in_row = |message| report(format!("the row with the internal number {id}: {message}"));
        let row = read_row(pager, table, cell, &mut found.values, hasher);
        let Some(row) = or_report(row, &in_row)? else {
            found.is_whole = false;
            return Ok(());
        };
        found.count += 1;
        if let Some((column, last)) = identity
            && matches!(row[column], Value::Integer(number) if number > last)
        {
            in_row(format!(
                "column '{}' has a number that is yet to be given out",
                table.columns[column].name
            ));
        }
        for (index, sum) in table.indexes.iter().zip(&mut found.entries) {
            if index.has_row(id) {
                match index.entry(&row, id) {
                    Ok(entry) => sum.add(hasher.hash_one(entry)),
                    Err(e) => in_row(format!("{} can't have it: {e}", describe(table, index))),
                }
            }
        }
        Ok(())
    };
    let is_whole = pages.walk(pager, table.root, &report, &mut visit)?;
    found.is_whole &= is_whole;
    Ok(found)
}

fn check_values(
    pager: &mut Pager,
    pages: &mut Pages,
    table: &Table,
    found: &Found,
    problems: &Problems,
    hasher: &RandomState,
) -> Result<()> {
    let report = |message| problems.add(Some(table), None, format!("its large values: {message}"));
    let mut sum = Sum::default();
    // The value that the last piece belongs to, and its length so far.
    let mut value: Option<(u64, u64)> = None;
    let is_whole = pages.walk::<Piece>(pager, table.values, &report, &mut |_, key, piece| {
        if key == large::NEXT {
            return Ok(());
        }
        value = Some(match value {
            Some((number, length)) if number == key.number => (number, length + piece.len() as u64),
            other => {
                if let Some(before) = other {
                    sum.add(hasher.hash_one(before));
                }
                (key.number, piece.len() as u64)
            }
        });
        Ok(())
    })?;
    if !is_whole {
        return Ok(());
    }
    if let Some(last) = value {
        sum.add(hasher.hash_one(last));
    }
    let next = or_report(large::next_number(pager, table.values), &report)?;
    if let (Some((number, _)), Some(next)) = (value, next)
        && number >= next
    {
        report("one has a number that is yet to be given out".into());
    }
    if found.is_whole && sum != found.values {
        report(format!(
            "there are {}, but the rows refer to {}",
            sum.count, found.values.count
        ));
    }
    Ok(())
}

fn check_index(
    pager: &mut Pager,
    pages: &mut Pages,
    table: &Table,
    place: usize,
    found: &Found,
    problems: &Problems,
    hasher: &RandomState,
) -> Result<()> {
    let index = &table.indexes[place];
    let report = |message| problems.add(Some(table), Some(index), message);
    let mut sum = Sum::default();
    let mut visit = |_: &mut Pager, key: Vec<u8>, value: &[u8]| {
        sum.add(hasher.hash_one((key, value)));
        Ok(())
    };
    let is_whole = pages.walk(pager, index.root, &report, &mut visit)?;
    let is_comparable = is_whole && found.is_whole && index.build != Build::Failed;
    // An index that is being built can have entries of later rows that aren't right yet.
    let is_finished = index.build == Build::Finished;
    if !is_comparable || (is_finished && sum == found.entries[place]) {
        return Ok(());
    }

    // Now it is worth the time to find out more.
    let (mut rows, mut missing) = (0, 0);
    let mut cursor = Cursor::<u64>::new(pager, table.root)?;
    while let Some((id, cell)) = cursor.next(pager)? {
        let cell = cell.to_vec();
        let row = read_row(pager, table, &cell, &mut Sum::default(), hasher)?;
        if !index.has_row(id) {
            continue;
        }
        let Ok((key, value)) = index.entry(&row, id) else {
            continue;
        };
        rows += 1;
        if btree::get(pager, index.root, &key)? != Some(&value[..]) {
            missing += 1;
        }
    }
    if !is_finished && missing == 0 {
        return Ok(());
    }
    let extra = match is_finished {
        true => sum.count + missing - rows,
        false => 0,
    };
    let repair = match &index.name {
        Some(name) => format!("REINDEX INDEX {}", quoted(name)),
        None => format!("REINDEX TABLE {}", quoted(&table.name)),
    };
    report(format!(
        "{missing} of {rows} rows have no entry, and {extra} entries don't belong to a row; \
         {repair} builds it again"
    ));
    Ok(())
}
