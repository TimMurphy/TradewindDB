//! Builds an index for a table that may have rows.
//!
//! This takes many commits, so that others don't have to wait for long. Nothing is
//! missed, because only one session commits at a time, and each goes by how far the
//! one before has saved that the index goes: whoever commits keeps the part up to
//! there up to date, and leaves the rest to the build.
//!
//! The entries of all rows in a snapshot are sorted first, unless the table is small. If
//! they fit in memory, and nobody else has committed by the time that they are sorted, they
//! are all that the index needs, and one commit adds them and finishes it. Otherwise:
//!
//! 1. They are sorted in a temporary file if they need it. Others can commit meanwhile.
//! 2. They are added in that order. In any other order, each could need another page of
//!    the index, which would have to be read and written again and again. Nobody looks at
//!    the index yet, and it officially goes to no row at all.
//! 3. It goes through the rows in the order of their ids, compares them with those of
//!    the snapshot, and corrects what is different. The index goes as far as that has
//!    come. Later rows can have entries that aren't right any more.
//!
//! In a unique index, an entry that is out of date can be in the way of a new one. Then
//! this starts again with an empty index, and adds the rows in the order of their ids, so
//! that the index never has anything but what it should. This is also how small tables are
//! done, in one commit.

use std::time::Duration;

use crate::catalog::{self, Build, Index, Table};
use crate::error::{Error, Result};
use crate::runs::{Queue, Sorted, Sorter};
use crate::storage::btree::{self, Cursor};
use crate::storage::entry;
use crate::storage::large::Values;
use crate::storage::pager::Pager;
use crate::storage::row;
use crate::value::Value;

/// How many rows to add in the first commit. A table with more is sorted first.
pub const ROWS: usize = 4000;

/// How much memory a commit can use for entries in any case.
const LEAST_MEMORY: usize = 1 << 20;

/// How long a commit should keep others from making theirs.
const TIME: Duration = Duration::from_millis(100);

/// How long to wait between commits. Without this, the build would often have the
/// lock for commits again before any of those who wait for it had woken up.
pub const PAUSE: Duration = Duration::from_millis(1);

/// How many bytes of each leaf a build leaves free: a tenth of the page. Entries that come
/// later go anywhere in the index, and each would split a leaf that is full.
const SPARE: usize = crate::storage::pager::PAGE_SIZE / 10;

/// What a commit of the build has done.
pub enum Step {
    /// Added some rows.
    Partial,
    /// Added the last rows. Statements can use the index from now on.
    Finished,
    /// Removed the index, because a row doesn't fit it.
    Removed(Error),
}

/// What the build goes on with.
enum Phase {
    /// Adding the entries of a snapshot in one commit, if nobody else has made one
    /// since.
    Sorted(InMemory),
    /// Adding the entries of a snapshot in their order.
    Entries(Sorted, Before),
    /// Comparing the rows with those of the snapshot.
    Changes(Before),
    /// Adding rows in the order of their ids.
    Rows,
}

/// How far the building of an index has come.
pub struct Progress {
    phase: Phase,
    /// How many rows to add in each commit. The more there are, the less often the same
    /// pages have to be written.
    rows: usize,
    most: usize,
}

impl Progress {
    /// There are never more than `most` rows in a commit.
    pub fn new(most: usize) -> Progress {
        Progress {
            phase: Phase::Rows,
            rows: ROWS.min(most),
            most,
        }
    }

    /// Sorts the entries of the table's rows if there are more than `unsorted`. To be
    /// called with a snapshot, before the first step.
    pub fn sort(
        &mut self,
        pager: &mut Pager,
        table: &Table,
        index: &Index,
        unsorted: usize,
    ) -> Result<()> {
        let mut cursor = Cursor::<u64>::new(pager, table.root)?;
        for _ in 0..=unsorted {
            if cursor.next(pager)?.is_none() {
                return Ok(());
            }
        }
        if let Some(entries) = InMemory::collect(pager, table, index, self.most)? {
            self.phase = Phase::Sorted(entries);
            return Ok(());
        }
        let mut sorter = Sorter::new(vec![(0, false)], None);
        let mut before = Before::default();
        let mut entries = Entries::from(pager, table, index, 0)?;
        while let Some((id, entry)) = entries.next(pager)? {
            let (key, value) = entry?;
            let id = Value::Integer(id.cast_signed());
            before.rows.push(pager, vec![id, Value::from(&key[..])])?;
            sorter.push(pager, vec![Value::from(key), Value::from(value)])?;
        }
        before.rows.finish(pager)?;
        before.advance(pager)?;
        self.phase = Phase::Entries(sorter.finish(pager)?, before);
        Ok(())
    }

    /// Whether something was in the way after the entries had been sorted.
    #[cfg(test)]
    pub fn has_started_again(&self) -> bool {
        matches!(self.phase, Phase::Rows)
    }

    /// Goes by how long the last commit has kept others from making theirs.
    pub fn adapt(&mut self, time: Duration) {
        let rows = self.rows as f64 * TIME.as_secs_f64() / time.as_secs_f64().max(1e-9);
        let (least, most) = (self.rows / 2, self.rows.saturating_mul(2));
        let rows = (rows as usize).clamp(least, most);
        self.rows = rows.max(ROWS).min(self.most);
    }

    /// Goes on with an index. To be called after [`Pager::start_writing`], and
    /// followed by a commit unless it fails.
    pub fn step(&mut self, pager: &mut Pager, table: &Table, index: &Index) -> Result<Step> {
        let error = match self.add(pager, table, index)? {
            Ok(Some(Build::Failed)) => Error::Constraint(format!(
                "another transaction has added a row to table '{}' that doesn't fit the index",
                table.name
            )),
            Ok(Some(build)) => {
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
            Ok(None) => return Ok(Step::Partial),
            Err(e) => e,
        };
        catalog::remove_index(pager, index)?;
        Ok(Step::Removed(error))
    }

    /// How long the last phase took for its rows says nothing about the next one.
    fn go_on_with(&mut self, phase: Phase) {
        self.phase = phase;
        self.rows = ROWS.min(self.most);
    }

    /// Adds or corrects the next rows, and returns how far the index goes then, unless it
    /// is yet to begin with that. The inner error is for a row that doesn't fit.
    fn add(
        &mut self,
        pager: &mut Pager,
        table: &Table,
        index: &Index,
    ) -> Result<std::result::Result<Option<Build>, Error>> {
        if let Phase::Sorted(entries) = &self.phase {
            if pager.view() == entries.view {
                // The table is as it was, so the index has all that it should with these.
                return Ok(match entries.add(pager, index)? {
                    true => Ok(Some(Build::Finished)),
                    false => Err(table.duplicate(index)),
                });
            }
            self.phase = entries.keep(pager)?;
        }
        let mut count = 0;
        let mut last = None;
        if let Phase::Entries(entries, _) = &mut self.phase {
            while let Some(entry) = entries.next(pager)? {
                let [Value::Blob(key), Value::Blob(value)] = &entry[..] else {
                    return Err(Error::corrupt("an entry was sorted wrongly"));
                };
                let key = key.to_vec();
                if !btree::append_new(pager, index.root, &mut last, &key, value, SPARE)? {
                    return Ok(Err(table.duplicate(index)));
                }
                count += 1;
                if count == self.rows {
                    return Ok(Ok(None));
                }
            }
        }
        if let Phase::Entries(_, before) = &mut self.phase {
            let before = std::mem::take(before);
            self.go_on_with(Phase::Changes(before));
            if count > 0 {
                return Ok(Ok(None));
            }
            // A commit that changes nothing would end the build.
        }
        // Others may have changed this since the last step.
        let build = catalog::read_build(pager, index)?;
        let Phase::Changes(before) = &mut self.phase else {
            return match build {
                Build::To(last) => add_rows(pager, table, index, last, self.rows),
                Build::Failed => Ok(Ok(Some(Build::Failed))),
                Build::Finished => Err(finished()),
            };
        };
        let build = match build {
            Build::To(last) => correct_rows(pager, table, index, last, self.rows, before)?,
            // What was in the way may have been out of date.
            Build::Failed => Ok(None),
            Build::Finished => return Err(finished()),
        };
        if !matches!(build, Ok(None)) {
            return Ok(build);
        }
        self.go_on_with(Phase::Rows);
        pager.remove_temporary();
        catalog::start_build_again(pager, table, index)?;
        Ok(Ok(None))
    }
}

fn finished() -> Error {
    Error::corrupt("an index was finished by somebody else")
}

/// The keys of the rows in a snapshot, in the order of the rows' ids.
#[derive(Default)]
struct Before {
    rows: Queue,
    /// The next one.
    next: Option<(u64, Vec<u8>)>,
}

impl Before {
    fn advance(&mut self, pager: &mut Pager) -> Result<()> {
        self.next = match self.rows.next(pager)?.as_deref() {
            None => None,
            Some([Value::Integer(id), Value::Blob(key)]) => {
                Some((id.cast_unsigned(), key.to_vec()))
            }
            Some(_) => return Err(Error::corrupt("a key was saved wrongly")),
        };
        Ok(())
    }

    /// The key of the next row if it has this id.
    fn take(&mut self, pager: &mut Pager, id: u64) -> Result<Option<Vec<u8>>> {
        let Some((_, key)) = self.next.take_if(|(next, _)| *next == id) else {
            return Ok(None);
        };
        self.advance(pager)?;
        Ok(Some(key))
    }
}

/// The entries of all rows in a snapshot, next to each other in memory, which takes much
/// less time than a row for each.
struct InMemory {
    /// The key and the value of each.
    bytes: Vec<u8>,
    places: Vec<Place>,
    /// The commit that they are from.
    view: u64,
}

/// Where an entry is.
#[derive(Clone, Copy)]
struct Place {
    /// The first bytes of the key in which keys differ, as a number that is in the
    /// order of the keys as far as it goes. Most comparisons need nothing else.
    first: u64,
    start: u32,
    key: u16,
    value: u16,
}

impl InMemory {
    /// Reads the table, and sorts the entries. Returns nothing if they don't fit in
    /// memory, or are more than `most`.
    fn collect(
        pager: &mut Pager,
        table: &Table,
        index: &Index,
        most: usize,
    ) -> Result<Option<InMemory>> {
        let view = pager.view();
        let (mut bytes, mut places) = (Vec::new(), Vec::<Place>::new());
        let mut entries = Entries::from(pager, table, index, 0)?;
        let (mut row, mut moved) = (Vec::new(), Vec::new());
        while let Some(id) = entries.next_row(pager, &mut row, &mut moved)? {
            let start = bytes.len();
            let key = index.entry_into(&row, id, &mut bytes)?;
            let used = bytes.len() + size_of_val(&places[..]);
            if places.len() >= most || used > pager.memory() || used > u32::MAX as usize {
                return Ok(None);
            }
            places.push(Place {
                first: 0,
                start: start as u32,
                key: key as u16,
                value: (bytes.len() - start - key) as u16,
            });
        }
        let mut entries = InMemory {
            bytes,
            places,
            view,
        };
        entries.sort();
        Ok(Some(entries))
    }

    fn key(&self, place: &Place) -> &[u8] {
        let start = place.start as usize;
        &self.bytes[start..start + usize::from(place.key)]
    }

    fn value(&self, place: &Place) -> &[u8] {
        let start = place.start as usize + usize::from(place.key);
        &self.bytes[start..start + usize::from(place.value)]
    }

    fn sort(&mut self) {
        let Some(one) = self.places.first() else {
            return;
        };
        // The keys of whole numbers, for example, are the same in most of their bytes. The
        // first bytes in which keys differ say as much about their order as all before
        // them, as far as every key goes.
        let one = self.key(one);
        let mut differs = vec![false; one.len()];
        for place in &self.places {
            let key = self.key(place);
            differs.truncate(key.len());
            for ((differs, a), b) in differs.iter_mut().zip(key).zip(one) {
                *differs |= a != b;
            }
        }
        let differing = (0..differs.len()).filter(|&at| differs[at]);
        let differing: Vec<usize> = differing.take(size_of::<u64>()).collect();
        let mut places = std::mem::take(&mut self.places);
        for place in &mut places {
            let key = self.key(place);
            let first = differing
                .iter()
                .fold(0, |first, &at| first << 8 | u64::from(key[at]));
            place.first = first;
        }
        places.sort_unstable_by(|a, b| {
            let ordering = a.first.cmp(&b.first);
            ordering.then_with(|| self.key(a).cmp(self.key(b)))
        });
        self.places = places;
    }

    /// Adds them to the index, which has to be empty. Returns whether all keys are
    /// different.
    fn add(&self, pager: &mut Pager, index: &Index) -> Result<bool> {
        let entries = self.places.iter();
        let entries = entries.map(|place| (self.key(place), self.value(place)));
        btree::append_all(pager, index.root, entries, SPARE)
    }

    /// Makes them what a build that takes many commits goes by.
    fn keep(&self, pager: &mut Pager) -> Result<Phase> {
        let mut ids = Vec::with_capacity(self.places.len());
        for place in &self.places {
            ids.push((entry::row_id(self.key(place), self.value(place))?, place));
        }
        ids.sort_unstable_by_key(|(id, _)| *id);
        let mut before = Before::default();
        for (id, place) in ids {
            let id = Value::Integer(id.cast_signed());
            before
                .rows
                .push(pager, vec![id, Value::from(self.key(place))])?;
        }
        before.rows.finish(pager)?;
        before.advance(pager)?;
        let entries = self.places.iter().map(|place| {
            vec![
                Value::from(self.key(place).to_vec()),
                Value::from(self.value(place).to_vec()),
            ]
        });
        let entries: Vec<_> = entries.collect();
        Ok(Phase::Entries(
            Sorted::InMemory(entries.into_iter()),
            before,
        ))
    }
}

type Entry = (Vec<u8>, Vec<u8>);

/// Reads the rows of a table, and makes their entries.
struct Entries<'t> {
    table: &'t Table,
    index: &'t Index,
    columns: Vec<bool>,
    values: Values<'t>,
    cursor: Cursor<u64>,
}

impl<'t> Entries<'t> {
    /// Starts with the first row whose id isn't less than `first`.
    fn from(
        pager: &mut Pager,
        table: &'t Table,
        index: &'t Index,
        first: u64,
    ) -> Result<Entries<'t>> {
        Ok(Entries {
            table,
            index,
            columns: table.columns_in([&index.columns[..]].into_iter()),
            values: Values {
                root: table.values,
                pending: None,
            },
            cursor: Cursor::at(pager, table.root, &first)?,
        })
    }

    /// Puts the values of the next row that the index needs into `row`, and returns its
    /// id.
    fn next_row(
        &mut self,
        pager: &mut Pager,
        row: &mut Vec<Value>,
        moved: &mut row::Moved,
    ) -> Result<Option<u64>> {
        let Some((id, bytes)) = self.cursor.next(pager)? else {
            return Ok(None);
        };
        let columns = &self.columns;
        match row::moved_row(bytes)? {
            Some(reference) => {
                let bytes = self.values.read(pager, reference)?;
                row::decode_some_into(&bytes, columns, row, moved)?;
            }
            None => row::decode_some_into(bytes, columns, row, moved)?,
        }
        self.values.fill(pager, row, moved.drain(..))?;
        self.table.complete(row, columns)?;
        Ok(Some(id))
    }

    /// The id and the entry of the next row. The inner error is for one that doesn't fit.
    fn next(
        &mut self,
        pager: &mut Pager,
    ) -> Result<Option<(u64, std::result::Result<Entry, Error>)>> {
        let Some((id, row)) = self.cursor.next(pager)? else {
            return Ok(None);
        };
        let columns = &self.columns;
        let (mut row, moved) = match row::moved_row(row)? {
            Some(reference) => row::decode_some(&self.values.read(pager, reference)?, columns)?,
            None => row::decode_some(row, columns)?,
        };
        self.values.fill(pager, &mut row, moved)?;
        self.table.complete(&mut row, columns)?;
        Ok(Some((
            id,
            match self.index.entry(&row, id) {
                Ok(entry) => Ok(entry),
                Err(e @ Error::Limit(_)) => Err(e),
                Err(e) => return Err(e),
            },
        )))
    }
}

/// Adds the rows after `last`, as long as they fit in memory.
fn add_rows(
    pager: &mut Pager,
    table: &Table,
    index: &Index,
    last: u64,
    rows: usize,
) -> Result<std::result::Result<Option<Build>, Error>> {
    let Some(first) = last.checked_add(1) else {
        return Ok(Ok(Some(Build::Finished)));
    };
    let mut entries = Entries::from(pager, table, index, first)?;
    let mut build = Build::Finished;
    let (mut added, mut memory) = (Vec::new(), 0);
    // Each commit waits for the disk, so very little memory would make this very slow.
    let most = pager.memory().max(LEAST_MEMORY);
    while let Some((id, entry)) = entries.next(pager)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => return Ok(Err(e)),
        };
        memory += size_of_val(&entry) + entry.0.len() + entry.1.len();
        added.push(entry);
        if added.len() >= rows || memory >= most {
            build = Build::To(id);
            break;
        }
    }
    Ok(match insert(pager, index, added)? {
        true => Ok(Some(build)),
        false => Err(table.duplicate(index)),
    })
}

/// Compares the rows after `last` with what the index has for them, which is what they had
/// `before`, and corrects it. Returns no [`Build`] if a new entry has the key of another
/// one. That may be out of date itself, or not.
fn correct_rows(
    pager: &mut Pager,
    table: &Table,
    index: &Index,
    mut last: u64,
    rows: usize,
    before: &mut Before,
) -> Result<std::result::Result<Option<Build>, Error>> {
    let Some(first) = last.checked_add(1) else {
        return Ok(Ok(Some(Build::Finished)));
    };
    let mut entries = Entries::from(pager, table, index, first)?;
    let mut next = entries.next(pager)?;
    let mut build = Build::Finished;
    let mut added = Vec::new();
    let mut count = 0;
    loop {
        let ids = [
            before.next.as_ref().map(|next| next.0),
            next.as_ref().map(|next| next.0),
        ];
        let Some(id) = ids.into_iter().flatten().min() else {
            break;
        };
        if count == rows {
            build = Build::To(last);
            break;
        }
        count += 1;
        last = id;
        let old = before.take(pager, id)?;
        let new = match next.take_if(|next| next.0 == id) {
            Some((_, Ok(entry))) => {
                next = entries.next(pager)?;
                Some(entry)
            }
            Some((_, Err(e))) => return Ok(Err(e)),
            None => None,
        };
        // The value of an entry only depends on the key and the id.
        if old.as_ref() == new.as_ref().map(|(key, _)| key) {
            continue;
        }
        if let Some(key) = old {
            btree::remove(pager, index.root, &key)?;
        }
        added.extend(new);
    }
    // Rows can take over each other's keys, so all old entries go first.
    Ok(Ok(insert(pager, index, added)?.then_some(build)))
}

/// Adds entries to an index. Returns whether all keys are new.
fn insert(pager: &mut Pager, index: &Index, mut entries: Vec<Entry>) -> Result<bool> {
    entries.sort_unstable();
    for (key, value) in &entries {
        if !btree::insert_new(pager, index.root, key, value)? {
            return Ok(false);
        }
    }
    Ok(true)
}
