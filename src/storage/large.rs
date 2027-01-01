//! Large values, which are compressed, and moved out of their rows if that isn't
//! enough.
//!
//! Each table that has any has another tree for them. They are cut into pieces
//! there, whose keys are the number of the value and the place of the piece. The
//! number that the next value gets is an entry of its own, before all others. No
//! number is used twice, so if a row stays the same, so do its large values.
//!
//! A row that is still too large for the table's tree, because it has many
//! columns, goes to this tree as well.
//!
//! The values that a transaction adds are in memory until it commits. They have
//! numbers of their own until then, which are at least [`PENDING`].

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::BTreeMap;

use super::btree::{self, Cursor};
use super::lz;
pub use super::node::Piece;
use super::node::{MAX_PIECE, MAX_VALUE};
use super::pager::{PageNo, Pager};
use super::row::{
    self, COMPRESSED_HEADER, Field, Kind, MAX_LENGTH, NUMBER_AT, Reference, Size, WHOLE_HEADER,
};
use crate::error::{Error, Result};
use crate::value::Value;

/// The most bytes that a row can have, without what has been moved out of it.
/// PostgreSQL has the same limit.
pub const MAX_ROW: usize = 8160;

/// The first number for values that aren't in the file yet.
pub const PENDING: u64 = 1 << 63;

/// Has the number for the next value.
const NEXT: Piece = Piece {
    number: 0,
    place: 0,
};

/// The large values that a transaction has added to a table.
pub type Pending = BTreeMap<u64, Vec<u8>>;

/// A value in a new row.
pub enum NewField<'v> {
    Value(&'v Value),
    /// One that another row has, as it is encoded there.
    Encoded(&'v [u8]),
}

/// A value while it is decided how to store it.
enum Part<'v> {
    /// One that can't be large, or is moved out already, as it is encoded.
    Small(Cow<'v, [u8]>),
    Whole(Kind, &'v [u8]),
    /// With the length of the value.
    Compressed(Kind, Cow<'v, [u8]>, u32),
    /// To be moved out, as it will be stored.
    Moved(Kind, Cow<'v, [u8]>, Size),
}

impl Part<'_> {
    /// How many bytes this takes up in the row.
    fn size(&self) -> usize {
        match self {
            Part::Small(bytes) => bytes.len(),
            Part::Whole(_, content) => WHOLE_HEADER + content.len(),
            Part::Compressed(_, content, _) => COMPRESSED_HEADER + content.len(),
            Part::Moved(_, _, size) => size.reference(),
        }
    }

    /// How much smaller the row gets if this is moved out.
    fn gain(&self) -> usize {
        let (length, compressed) = match self {
            Part::Whole(..) => (0, None),
            Part::Compressed(..) => (0, Some(0)),
            Part::Small(_) | Part::Moved(..) => return 0,
        };
        let reference = Size { length, compressed }.reference();
        self.size().saturating_sub(reference)
    }

    fn compress(&mut self) {
        if let Part::Whole(kind, content) = self
            && let Some(compressed) = lz::compress(content)
        {
            *self = Part::Compressed(*kind, compressed.into(), content.len() as u32);
        }
    }

    fn move_out(&mut self) {
        let (kind, bytes, length, compressed) = match self {
            Part::Whole(kind, content) => {
                (*kind, Cow::Borrowed(*content), content.len() as u32, None)
            }
            Part::Compressed(kind, content, length) => {
                let compressed = Some(content.len() as u32);
                (*kind, std::mem::take(content), *length, compressed)
            }
            Part::Small(_) | Part::Moved(..) => return,
        };
        *self = Part::Moved(kind, bytes, Size { length, compressed });
    }
}

/// A row that is small enough to be stored, and the values that have been moved
/// out of it for that.
pub struct NewRow {
    bytes: Vec<u8>,
    /// Each with the place in `bytes` where its number has to go.
    moved: Vec<(usize, Vec<u8>)>,
}

impl NewRow {
    /// Compresses the largest values of a row, and then moves the largest out of it,
    /// until it fits in the table's tree or until this doesn't help any more. What
    /// wouldn't fit even by itself is moved out as soon as it is compressed.
    pub fn new<'v>(fields: impl Iterator<Item = NewField<'v>>) -> Result<NewRow> {
        let mut parts = Vec::new();
        for field in fields {
            let part = match field {
                NewField::Value(value) => match row::content(value) {
                    Some((kind, content)) => Part::Whole(kind, content),
                    None => {
                        let mut bytes = Vec::new();
                        row::encode_small(value, &mut bytes);
                        Part::Small(bytes.into())
                    }
                },
                NewField::Encoded(bytes) => match row::take_field(&mut { bytes })? {
                    Field::Whole(kind, content) => Part::Whole(kind, content),
                    Field::Compressed(kind, content, length) => {
                        Part::Compressed(kind, content.into(), length)
                    }
                    _ => Part::Small(bytes.into()),
                },
            };
            if let Part::Whole(_, content) = part
                && content.len() > MAX_LENGTH
            {
                return Err(Error::Limit(format!(
                    "a value has {} bytes, but the most allowed is {MAX_LENGTH}",
                    content.len()
                )));
            }
            parts.push(part);
        }
        let mut size = parts.iter().map(Part::size).sum();
        // The short values stay where they are if the row is allowed to have them.
        // Reading them one by one would take longer than reading the whole row.
        for (moves, least, most) in [
            (false, 16, MAX_VALUE),
            (true, 16, MAX_VALUE),
            (true, 1, MAX_ROW),
        ] {
            if size <= most {
                break;
            }
            // From the largest to the smallest.
            let large = parts.iter_mut().filter(|part| part.gain() >= least);
            let mut large: Vec<_> = large.collect();
            large.sort_by_key(|part| Reverse(part.size()));
            for part in large {
                if size <= most {
                    break;
                }
                size -= part.size();
                if !moves {
                    part.compress();
                }
                if moves || part.size() > MAX_VALUE {
                    part.move_out();
                }
                size += part.size();
            }
        }
        if size > MAX_ROW {
            return Err(Error::Limit(format!(
                "a row takes {size} bytes without its large values, but the most allowed is \
                 {MAX_ROW}"
            )));
        }
        let mut new = NewRow {
            bytes: Vec::with_capacity(size),
            moved: Vec::new(),
        };
        for part in parts {
            match part {
                Part::Small(bytes) => new.bytes.extend(&bytes[..]),
                Part::Whole(kind, content) => row::encode_whole(kind, content, &mut new.bytes)?,
                Part::Compressed(kind, content, length) => {
                    row::encode_compressed(kind, &content, length, &mut new.bytes);
                }
                Part::Moved(kind, content, size) => {
                    let place = new.bytes.len() + NUMBER_AT;
                    new.moved.push((place, content.into_owned()));
                    let reference = Reference {
                        number: 0,
                        kind,
                        size,
                    };
                    row::encode_reference(reference, &mut new.bytes);
                }
            }
        }
        Ok(new)
    }

    /// Adds the values to those that wait for the commit, of which `next` is the
    /// next one. Returns the row.
    pub fn add_to(mut self, pending: &mut Pending, next: &mut u64) -> Vec<u8> {
        for (place, value) in self.moved {
            let number = PENDING + *next;
            *next += 1;
            self.bytes[place..place + 8].copy_from_slice(&number.to_le_bytes());
            pending.insert(number, value);
        }
        self.bytes
    }
}

/// Where the large values of a table are.
#[derive(Clone, Copy)]
pub struct Values<'c> {
    /// The root of the tree for them, or 0 if there is none.
    pub root: PageNo,
    /// Those that the transaction has added.
    pub pending: Option<&'c Pending>,
}

impl Values<'_> {
    /// The content of a value or row.
    pub fn read(&self, pager: &mut Pager, reference: Reference) -> Result<Vec<u8>> {
        let Reference { number, size, .. } = reference;
        size.unpack(self.read_stored(pager, number, size.stored())?)
    }

    fn read_stored(&self, pager: &mut Pager, number: u64, length: u32) -> Result<Vec<u8>> {
        if number >= PENDING {
            let value = self.pending.and_then(|pending| pending.get(&number));
            return value.cloned().ok_or_else(missing);
        }
        if self.root == 0 {
            return Err(missing());
        }
        let length = length as usize;
        let first = Piece { number, place: 0 };
        let mut cursor = Cursor::at(pager, self.root, &first)?;
        let mut bytes = Vec::new();
        let mut place = 0;
        while bytes.len() < length {
            if place % 256 == 0 {
                pager.interrupter().check()?;
            }
            match cursor.next(pager)? {
                Some((key, piece)) if key == (Piece { number, place }) && !piece.is_empty() => {
                    // The length may be damaged, but not by more than this.
                    if bytes.is_empty() && piece.len() < length {
                        bytes.reserve(length.min(1 << 20));
                    }
                    bytes.extend(piece);
                }
                _ => return Err(missing()),
            }
            place += 1;
        }
        match bytes.len() == length {
            true => Ok(bytes),
            false => Err(missing()),
        }
    }

    /// The bytes of a row, for which the table's tree has `cell`.
    pub fn row<'b>(&self, pager: &mut Pager, cell: Cow<'b, [u8]>) -> Result<Cow<'b, [u8]>> {
        match row::moved_row(&cell)? {
            Some(reference) => Ok(self.read(pager, reference)?.into()),
            None => Ok(cell),
        }
    }

    /// Adds the values that weren't in the row.
    pub fn fill(
        &self,
        pager: &mut Pager,
        values: &mut [Value],
        moved: impl IntoIterator<Item = (usize, Reference)>,
    ) -> Result<()> {
        for (place, reference) in moved {
            values[place] = reference.kind.value(self.read(pager, reference)?)?;
        }
        Ok(())
    }

    /// The values of these columns of a row. The others are `NULL`.
    pub fn decode(&self, pager: &mut Pager, row: &[u8], columns: &[bool]) -> Result<Vec<Value>> {
        let (mut values, moved) = row::decode_some(row, columns)?;
        self.fill(pager, &mut values, moved)?;
        Ok(values)
    }
}

fn missing() -> Error {
    Error::corrupt("a large value is missing or damaged")
}

/// Makes the tree for the large values of a table.
pub fn create(pager: &mut Pager) -> Result<PageNo> {
    let root = btree::create::<Piece>(pager)?;
    btree::insert(pager, root, &NEXT, &1u64.to_le_bytes())?;
    Ok(root)
}

/// Writes the rows of a table during a commit, and their large values.
pub struct Writer<'c> {
    /// The root of the tree for large values. It is made when there is a first
    /// one.
    pub root: PageNo,
    pending: &'c Pending,
    /// The number for the next value, once it is known.
    next: Option<u64>,
}

impl<'c> Writer<'c> {
    pub fn new(root: PageNo, pending: &'c Pending) -> Writer<'c> {
        Writer {
            root,
            pending,
            next: None,
        }
    }

    /// What the table's tree gets for a row. Adds the large values that the
    /// transaction has added.
    pub fn add<'r>(&mut self, pager: &mut Pager, row: &'r [u8]) -> Result<Cow<'r, [u8]>> {
        let mut row = Cow::Borrowed(row);
        // Most rows are small, and have none.
        if !self.pending.is_empty() {
            let mut rest = &row[..];
            let mut places = Vec::new();
            while !rest.is_empty() {
                let place = row.len() - rest.len();
                if let Field::Moved(reference) = row::take_field(&mut rest)?
                    && reference.number >= PENDING
                {
                    places.push((place + NUMBER_AT, reference.number));
                }
            }
            for (place, number) in places {
                let value = self.pending.get(&number).ok_or_else(missing)?;
                let number = self.write(pager, value)?;
                row.to_mut()[place..place + 8].copy_from_slice(&number.to_le_bytes());
            }
        }
        if row.len() > MAX_VALUE {
            let number = self.write(pager, &row)?;
            row = row::encode_moved_row(number, row.len() as u32).into();
        }
        Ok(row)
    }

    /// Adds a value, and returns its number.
    fn write(&mut self, pager: &mut Pager, value: &[u8]) -> Result<u64> {
        if self.root == 0 {
            self.root = create(pager)?;
        }
        let number = match self.next {
            Some(number) => number,
            None => next_number(pager, self.root)?,
        };
        if number + 1 >= PENDING {
            return Err(Error::Limit("the table has run out of large values".into()));
        }
        self.next = Some(number + 1);
        for (place, piece) in value.chunks(MAX_PIECE).enumerate() {
            let key = Piece {
                number,
                place: place as u32,
            };
            btree::insert(pager, self.root, &key, piece)?;
        }
        Ok(number)
    }

    /// Removes the large values that an old row has and the new one doesn't, and
    /// the row itself if it isn't in the table's tree. `cell` is what that had
    /// for it, and `old` the whole row.
    pub fn remove(
        &self,
        pager: &mut Pager,
        cell: &[u8],
        old: &[u8],
        new: Option<&[u8]>,
    ) -> Result<()> {
        let mut gone = row::references(old)?;
        if !gone.is_empty()
            && let Some(new) = new
        {
            let kept = row::references(new)?;
            gone.retain(|reference| !kept.contains(reference));
        }
        gone.extend(row::moved_row(cell)?);
        for Reference { number, size, .. } in gone {
            for place in 0..size.stored().div_ceil(MAX_PIECE as u32) {
                btree::remove(pager, self.root, &Piece { number, place })?;
            }
        }
        Ok(())
    }

    /// Saves which number comes next. To be called at the end.
    pub fn finish(self, pager: &mut Pager) -> Result<()> {
        match self.next {
            Some(next) => btree::replace(pager, self.root, &NEXT, &next.to_le_bytes()),
            None => Ok(()),
        }
    }
}

fn next_number(pager: &mut Pager, root: PageNo) -> Result<u64> {
    let next = btree::get(pager, root, &NEXT)?.ok_or_else(missing)?;
    let next = next.try_into().map_err(|_| missing())?;
    Ok(u64::from_le_bytes(next))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Makes sure that the tree for the large values of a table has all that its
    /// rows refer to, each once, and nothing else.
    pub fn check_values(pager: &mut Pager, table: PageNo, root: PageNo) -> Result<()> {
        let mut expected = BTreeMap::new();
        let mut cells = Vec::new();
        let mut cursor = Cursor::<u64>::new(pager, table)?;
        while let Some((_, cell)) = cursor.next(pager)? {
            assert!(cell.len() <= MAX_VALUE);
            cells.push(cell.to_vec());
        }
        let values = Values {
            root,
            pending: None,
        };
        for cell in cells {
            let row = values.row(pager, Cow::Borrowed(&cell))?;
            let moved = row::moved_row(&cell)?;
            for reference in row::references(&row)?.into_iter().chain(moved) {
                let old = expected.insert(reference.number, reference.size.stored() as usize);
                assert!(old.is_none(), "a large value belongs to two rows");
            }
        }
        if root == 0 {
            assert!(expected.is_empty());
            return Ok(());
        }
        let next = next_number(pager, root)?;
        assert!(expected.keys().all(|&number| number < next));
        let mut found = BTreeMap::new();
        let mut cursor = Cursor::<Piece>::new(pager, root)?;
        while let Some((key, piece)) = cursor.next(pager)? {
            if key != NEXT {
                *found.entry(key.number).or_default() += piece.len();
            }
        }
        assert!(found == expected, "{found:?} rather than {expected:?}");
        Ok(())
    }
}
