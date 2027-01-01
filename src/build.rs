//! Builds an index for a table that may have rows.
//!
//! This takes many commits, so that others don't have to wait for long. Each
//! goes on with the next rows, in the order of their ids, and saves how far the
//! index goes now. Whoever else commits keeps the part up to there up to date,
//! and leaves the rest to the build. Nothing is missed, because only one session
//! commits at a time, and each goes by what the one before has saved.

use std::time::Duration;

use crate::catalog::{self, Build, Index, Table};
use crate::error::{Error, Result};
use crate::storage::btree::{self, Cursor};
use crate::storage::large::Values;
use crate::storage::pager::Pager;
use crate::storage::row;

/// How many rows to add in each commit.
pub const ROWS: usize = 4000;

/// How long to wait between commits. Without this, the build would often have the
/// lock for commits again before any of those who wait for it had woken up.
pub const PAUSE: Duration = Duration::from_millis(1);

/// What a commit of the build has done.
pub enum Step {
    /// Added some rows.
    Partial,
    /// Added the last rows. Statements can use the index from now on.
    Finished,
    /// Removed the index, because a row doesn't fit it.
    Removed(Error),
}

/// Goes on with an index. To be called after [`Pager::start_writing`], and
/// followed by a commit unless it fails.
pub fn step(pager: &mut Pager, table: &Table, index: &Index, rows: usize) -> Result<Step> {
    let error = match add_rows(pager, table, index, rows)? {
        Ok(Build::Failed) => Error::Constraint(format!(
            "another transaction has added a row to table '{}' that doesn't fit the index",
            table.name
        )),
        Ok(build) => {
            match index.replaces() {
                // From here on, the other one has what this has.
                Some(number) if build == Build::Finished => {
                    catalog::replace_index(pager, table, number, index)?;
                }
                _ => catalog::set_build(pager, table, index, build)?,
            }
            return Ok(match build {
                Build::Finished => Step::Finished,
                _ => Step::Partial,
            });
        }
        Err(e) => e,
    };
    catalog::remove_index(pager, index)?;
    Ok(Step::Removed(error))
}

/// Adds the next rows, and returns how far the index goes then. The inner error
/// is for a row that doesn't fit.
fn add_rows(
    pager: &mut Pager,
    table: &Table,
    index: &Index,
    rows: usize,
) -> Result<std::result::Result<Build, Error>> {
    // Others may have changed this since the last step.
    let mut last = match catalog::read_build(pager, index)? {
        Build::To(last) => last,
        Build::Failed => return Ok(Ok(Build::Failed)),
        Build::Finished => return Err(Error::corrupt("an index was finished by somebody else")),
    };
    let Some(first) = last.checked_add(1) else {
        return Ok(Ok(Build::Finished));
    };
    let columns = table.columns_in([&index.columns[..]].into_iter());
    let values = Values {
        root: table.values,
        pending: None,
    };
    let mut cursor = Cursor::at(pager, table.root, &first)?;
    for _ in 0..rows {
        let Some((id, row)) = cursor.next(pager)? else {
            return Ok(Ok(Build::Finished));
        };
        let (mut row, moved) = match row::moved_row(row)? {
            Some(reference) => row::decode_some(&values.read(pager, reference)?, &columns)?,
            None => row::decode_some(row, &columns)?,
        };
        values.fill(pager, &mut row, moved)?;
        table.complete(&mut row, &columns)?;
        let (key, value) = match index.entry(&row, id) {
            Ok(entry) => entry,
            Err(e @ Error::Limit(_)) => return Ok(Err(e)),
            Err(e) => return Err(e),
        };
        if !btree::insert_new(pager, index.root, &key, &value)? {
            return Ok(Err(table.duplicate(index)));
        }
        last = id;
    }
    Ok(Ok(Build::To(last)))
}
