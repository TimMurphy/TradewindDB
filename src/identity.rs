//! Numbers that are assigned automatically, for `GENERATED ... AS IDENTITY`.
//!
//! The catalog has the last number of each such table, which a commit raises to
//! the largest one that its rows have. Until then, others know a transaction's
//! numbers by its claims, and take larger ones. So nobody waits, and numbers are
//! missing where a transaction was rolled back, or has taken more than it used.

use crate::catalog::{Catalog, Table};
use crate::changes::TableId;
use crate::error::{Error, Result};
use crate::storage::pager::Pager;

/// The most numbers that a transaction takes at once. It starts with one.
const MOST: i64 = 1024;

/// The numbers that a transaction has for a table.
#[derive(Debug, Default, PartialEq)]
pub struct Numbers {
    /// The largest one that is in one of its rows, or 0.
    pub last: i64,
    /// The last one that it has used or left out, of those that it has taken.
    used: i64,
    /// The last one that it has taken.
    end: i64,
    /// How many it took the last time.
    taken: i64,
}

impl Numbers {
    /// A number that no row has, and that nobody else gets.
    pub fn next(&mut self, pager: &mut Pager, catalog: &Catalog, table: &Table) -> Result<i64> {
        let is_taken = match table.id {
            TableId::New(_) => self.used < i64::MAX,
            TableId::Stored(_) => self.used < self.end || self.take(pager, catalog, table)?,
        };
        if !is_taken {
            return Err(Error::Limit(format!(
                "table '{}' has run out of numbers for its rows",
                table.name
            )));
        }
        self.used += 1;
        self.last = self.last.max(self.used);
        Ok(self.used)
    }

    /// Takes more numbers, unless there are none left.
    fn take(&mut self, pager: &mut Pager, catalog: &Catalog, table: &Table) -> Result<bool> {
        let count = (self.taken * 2).clamp(1, MOST);
        pager.look_for_changes()?;
        let mut least = catalog.last_number(pager, table)?.max(self.last);
        loop {
            let Some(taken) = pager.take_numbers(table.number, least, count)? else {
                return Ok(false);
            };
            let (first, last) = taken.into_inner();
            // Whoever had numbers may have committed them in between, and given up
            // their claims. From now on, others can see these.
            pager.look_for_changes()?;
            least = catalog.last_number(pager, table)?;
            if least < first {
                (self.used, self.end, self.taken) = (first - 1, last, count);
                return Ok(true);
            }
        }
    }

    /// To be called with each number that the statement gives a row itself.
    pub fn add(&mut self, number: i64) {
        self.last = self.last.max(number);
        self.used = self.used.max(number);
    }

    /// Lets others know of the numbers that were added, so that they take larger
    /// ones. To be called at the end of the statement.
    pub fn claim(&mut self, pager: &mut Pager, catalog: &Catalog, table: &Table) -> Result<()> {
        if let TableId::Stored(_) = table.id
            && self.last > self.end
        {
            // It takes some that follow them, unless these are the last ones.
            self.take(pager, catalog, table)?;
        }
        Ok(())
    }
}
