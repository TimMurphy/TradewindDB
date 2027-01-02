//! The layout of one B+tree page.
//!
//! | Bytes | Contents |
//! | --- | --- |
//! | 0..2 | Kind: 1 for a leaf and 2 for an interior page of a table, 4 and 5 for those of an index, 6 and 7 for those of large values, 3 and 8 for free pages |
//! | 2..4 | Number of cells |
//! | 4..6 | Offset of the lowest cell |
//! | 6..8 | Unused |
//! | 8..12 | Link: a leaf's next leaf (0 for none), or an interior page's last child |
//! | 12.. | Slots: the offset of each cell as a `u16`, in key order |
//! | 4092.. | The page's checksum, which the pager looks after |
//!
//! Cells fill the page from the checksum towards the slots. In a table's tree,
//! a cell is a `u64` key, a `u16` length and that many bytes of payload. In an
//! index, whose keys are byte strings, it is the lengths of the key and of the
//! payload as `u16`s, the key and the payload. In a tree of large values, it is
//! like in a table, but the key has another 4 bytes.
//!
//! In a leaf the payload is the value. In an interior page it is the number of
//! the child page whose keys are no greater than the cell's key; the last child
//! has the rest.
//!
//! A free page isn't part of a tree, and its link leads to the next one. One of kind 8 was
//! the root of a tree whose other pages are free too. Instead of slots and cells it has the
//! numbers of its children, the first one last. These still have what they had in the tree.
//!
//! Pages come from a file that may be damaged, so every offset is checked.

use std::cmp::Ordering;

use super::pager::{PAGE_END, Page, PageNo};
use crate::error::{Error, Result};

const HEADER: usize = 12;
const SLOT: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Leaf = 1,
    Interior = 2,
    /// Not part of a tree. The link leads to the next free page.
    Free = 3,
    IndexLeaf = 4,
    IndexInterior = 5,
    PieceLeaf = 6,
    PieceInterior = 7,
    /// Like [`Kind::Free`], and the pages below it are free, too.
    FreeTree = 8,
}

/// What a tree's entries are ordered by. Each type of key has its own kinds of
/// pages, so that one kind of tree isn't taken for the other.
pub trait Key: Clone {
    /// A key in a page.
    type Ref<'p>: Copy;

    const LEAF: Kind;
    const INTERIOR: Kind;
    /// The largest space that a cell of a leaf takes up, including its slot.
    const MAX_CELL: usize;

    fn to_owned(key: Self::Ref<'_>) -> Self;
    /// Makes this the same as a key in a page.
    fn set(&mut self, key: Self::Ref<'_>) {
        *self = Self::to_owned(key);
    }
    fn compare(&self, other: &Self::Ref<'_>) -> Ordering;
    /// Makes sure that an entry is small enough for a tree.
    fn check_size(&self, value: &[u8]) -> Result<()>;
    /// What an error message calls the entry.
    fn describe(&self) -> String;

    /// The size of a cell with this key, without the payload.
    fn size(&self) -> usize;
    /// Writes all of a cell but its payload.
    fn write(&self, cell: &mut [u8], payload: usize);
    /// Reads a cell at the start of `bytes`. Returns its key, and where its
    /// payload starts and ends, which may be too far. Returns `None` if the
    /// rest doesn't fit.
    fn read(bytes: &[u8]) -> Option<(Self::Ref<'_>, usize, usize)>;
}

fn take_u16(bytes: &[u8], at: usize) -> Option<usize> {
    let bytes = bytes.get(at..at + 2)?;
    Some(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
}

/// The largest value in a table's tree. At least four cells of this size fit in
/// a page, which guarantees that a full page can always be split in two.
pub const MAX_VALUE: usize = 1000;

/// The keys of a table's tree, which are the ids of its rows.
impl Key for u64 {
    type Ref<'p> = u64;

    const LEAF: Kind = Kind::Leaf;
    const INTERIOR: Kind = Kind::Interior;
    const MAX_CELL: usize = SLOT + 10 + MAX_VALUE;

    fn to_owned(key: u64) -> u64 {
        key
    }

    fn compare(&self, other: &u64) -> Ordering {
        self.cmp(other)
    }

    fn check_size(&self, value: &[u8]) -> Result<()> {
        if value.len() > MAX_VALUE {
            return Err(Error::Limit(format!(
                "a row takes {} bytes, but the most allowed is {MAX_VALUE}",
                value.len()
            )));
        }
        Ok(())
    }

    fn describe(&self) -> String {
        format!("key {self}")
    }

    fn size(&self) -> usize {
        10
    }

    fn write(&self, cell: &mut [u8], payload: usize) {
        cell[..8].copy_from_slice(&self.to_le_bytes());
        cell[8..10].copy_from_slice(&(payload as u16).to_le_bytes());
    }

    fn read(bytes: &[u8]) -> Option<(u64, usize, usize)> {
        let key = u64::from_le_bytes(*bytes.first_chunk()?);
        Some((key, 10, 10 + take_u16(bytes, 8)?))
    }
}

/// The largest key in an index, and the largest value, which is a row's id. At
/// least four cells with both fit in a page here too.
pub const MAX_KEY: usize = 1000;
pub const MAX_INDEX_VALUE: usize = 8;

/// The keys of an index, which are compared byte by byte.
impl Key for Vec<u8> {
    type Ref<'p> = &'p [u8];

    const LEAF: Kind = Kind::IndexLeaf;
    const INTERIOR: Kind = Kind::IndexInterior;
    const MAX_CELL: usize = SLOT + 4 + MAX_KEY + MAX_INDEX_VALUE;

    fn to_owned(key: &[u8]) -> Vec<u8> {
        key.to_vec()
    }

    /// Uses the memory that it has.
    fn set(&mut self, key: &[u8]) {
        self.clear();
        self.extend_from_slice(key);
    }

    fn compare(&self, other: &&[u8]) -> Ordering {
        self.as_slice().cmp(other)
    }

    fn check_size(&self, value: &[u8]) -> Result<()> {
        if self.len() > MAX_KEY || value.len() > MAX_INDEX_VALUE {
            return Err(Error::Limit(format!(
                "a row's key in an index takes {} bytes, but the most allowed is {MAX_KEY}",
                self.len()
            )));
        }
        Ok(())
    }

    fn describe(&self) -> String {
        "an entry of an index".into()
    }

    fn size(&self) -> usize {
        4 + self.len()
    }

    fn write(&self, cell: &mut [u8], payload: usize) {
        cell[..2].copy_from_slice(&(self.len() as u16).to_le_bytes());
        cell[2..4].copy_from_slice(&(payload as u16).to_le_bytes());
        cell[4..4 + self.len()].copy_from_slice(self);
    }

    fn read(bytes: &[u8]) -> Option<(&[u8], usize, usize)> {
        let end = 4 + take_u16(bytes, 0)?;
        Some((bytes.get(4..end)?, end, end + take_u16(bytes, 2)?))
    }
}

/// The key of a part of a large value: the number of the value, and the place of
/// the part, counting from 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Piece {
    pub number: u64,
    pub place: u32,
}

/// The largest part. Four of them fit in a page.
pub const MAX_PIECE: usize = 1000;

impl Key for Piece {
    type Ref<'p> = Piece;

    const LEAF: Kind = Kind::PieceLeaf;
    const INTERIOR: Kind = Kind::PieceInterior;
    const MAX_CELL: usize = SLOT + 14 + MAX_PIECE;

    fn to_owned(key: Piece) -> Piece {
        key
    }

    fn compare(&self, other: &Piece) -> Ordering {
        self.cmp(other)
    }

    fn check_size(&self, value: &[u8]) -> Result<()> {
        match value.len() > MAX_PIECE {
            true => Err(Error::corrupt("a piece of a value is too large")),
            false => Ok(()),
        }
    }

    fn describe(&self) -> String {
        format!("piece {} of value {}", self.place, self.number)
    }

    fn size(&self) -> usize {
        14
    }

    fn write(&self, cell: &mut [u8], payload: usize) {
        cell[..8].copy_from_slice(&self.number.to_le_bytes());
        cell[8..12].copy_from_slice(&self.place.to_le_bytes());
        cell[12..14].copy_from_slice(&(payload as u16).to_le_bytes());
    }

    fn read(bytes: &[u8]) -> Option<(Piece, usize, usize)> {
        let (number, rest) = bytes.split_first_chunk()?;
        let key = Piece {
            number: u64::from_le_bytes(*number),
            place: u32::from_le_bytes(*rest.first_chunk()?),
        };
        Some((key, 14, 14 + take_u16(bytes, 12)?))
    }
}

/// The space a cell takes up, including its slot.
pub fn cell_size<K: Key>(key: &K, payload: usize) -> usize {
    SLOT + key.size() + payload
}

/// The space a page has for cells and their slots.
pub const CAPACITY: usize = PAGE_END - HEADER;
const _: () = assert!(4 * <u64 as Key>::MAX_CELL <= CAPACITY);
const _: () = assert!(4 * <Vec<u8> as Key>::MAX_CELL <= CAPACITY);
const _: () = assert!(4 * <Piece as Key>::MAX_CELL <= CAPACITY);

fn damaged() -> Error {
    Error::corrupt("a page is damaged")
}

fn read_u16(page: &Page, at: usize) -> usize {
    usize::from(u16::from_le_bytes([page[at], page[at + 1]]))
}

/// `value` is always an offset or count within a page, so it fits.
fn write_u16(page: &mut Page, at: usize, value: usize) {
    page[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
}

/// Makes `page` an empty node.
pub fn init(page: &mut Page, kind: Kind, link: PageNo) {
    page.fill(0);
    write_u16(page, 0, kind as usize);
    write_u16(page, 4, PAGE_END);
    set_link(page, link);
}

pub fn kind(page: &Page) -> Result<Kind> {
    match read_u16(page, 0) {
        1 => Ok(Kind::Leaf),
        2 => Ok(Kind::Interior),
        3 => Ok(Kind::Free),
        4 => Ok(Kind::IndexLeaf),
        5 => Ok(Kind::IndexInterior),
        6 => Ok(Kind::PieceLeaf),
        7 => Ok(Kind::PieceInterior),
        8 => Ok(Kind::FreeTree),
        _ => Err(damaged()),
    }
}

pub fn count(page: &Page) -> Result<usize> {
    let count = read_u16(page, 2);
    if HEADER + count * SLOT > PAGE_END {
        return Err(damaged());
    }
    Ok(count)
}

pub fn link(page: &Page) -> PageNo {
    PageNo::from_le_bytes([page[8], page[9], page[10], page[11]])
}

pub fn set_link(page: &mut Page, link: PageNo) {
    page[8..12].copy_from_slice(&link.to_le_bytes());
}

/// Where the cell at `index` starts, its key, and where its payload is.
fn locate<K: Key>(
    page: &Page,
    index: usize,
) -> Result<(usize, K::Ref<'_>, std::ops::Range<usize>)> {
    if index >= count(page)? {
        return Err(damaged());
    }
    let start = read_u16(page, HEADER + index * SLOT);
    if !(HEADER..PAGE_END).contains(&start) {
        return Err(damaged());
    }
    let bytes = &page[start..PAGE_END];
    let (key, payload, end) = K::read(bytes).ok_or_else(damaged)?;
    if end > bytes.len() {
        return Err(damaged());
    }
    Ok((start, key, start + payload..start + end))
}

/// The key and payload of the cell at `index`, which the caller knows to be less than
/// [`count`].
pub fn cell_in<K: Key>(page: &Page, index: usize) -> Result<(K::Ref<'_>, &[u8])> {
    let start = read_u16(page, HEADER + index * SLOT);
    if !(HEADER..PAGE_END).contains(&start) {
        return Err(damaged());
    }
    let bytes = &page[start..PAGE_END];
    let (key, payload, end) = K::read(bytes).ok_or_else(damaged)?;
    let payload = bytes.get(payload..end).ok_or_else(damaged)?;
    Ok((key, payload))
}

/// The key and payload of a cell.
pub fn cell<K: Key>(page: &Page, index: usize) -> Result<(K::Ref<'_>, &[u8])> {
    let (_, key, payload) = locate::<K>(page, index)?;
    Ok((key, &page[payload]))
}

/// The child page at `index`, where the index after the last cell stands for
/// the link.
pub fn child<K: Key>(page: &Page, index: usize) -> Result<PageNo> {
    if index == count(page)? {
        return Ok(link(page));
    }
    child_of(cell::<K>(page, index)?.1)
}

/// Decodes the payload of an interior page's cell.
pub fn child_of(payload: &[u8]) -> Result<PageNo> {
    let bytes = payload.try_into().map_err(|_| damaged())?;
    Ok(PageNo::from_le_bytes(bytes))
}

/// The children of a page of any kind of tree, from the first to the last. A leaf has none.
pub fn children(page: &Page) -> Result<Vec<PageNo>> {
    fn of<K: Key>(page: &Page) -> Result<Vec<PageNo>> {
        let count = count(page)?;
        if count >= MAX_CHILDREN {
            return Err(damaged());
        }
        (0..=count).map(|index| child::<K>(page, index)).collect()
    }
    match kind(page)? {
        Kind::Leaf | Kind::IndexLeaf | Kind::PieceLeaf => Ok(Vec::new()),
        Kind::Interior => of::<u64>(page),
        Kind::IndexInterior => of::<Vec<u8>>(page),
        Kind::PieceInterior => of::<Piece>(page),
        Kind::Free | Kind::FreeTree => Err(Error::corrupt("a page is in the list twice")),
    }
}

/// The most children that an interior page can have.
const MAX_CHILDREN: usize = CAPACITY / (SLOT + 4 + CHILD) + 1;
/// The size of the number of a child.
const CHILD: usize = size_of::<PageNo>();
const _: () = assert!(MAX_CHILDREN * CHILD <= CAPACITY);

/// Makes `page` a free one, with the children that it had in a tree.
pub fn init_free(page: &mut Page, children: &[PageNo], next: PageNo) {
    if children.is_empty() {
        return init(page, Kind::Free, next);
    }
    init(page, Kind::FreeTree, next);
    write_u16(page, 2, children.len());
    // The last is taken first, and pages are best used in order.
    for (place, child) in children.iter().rev().enumerate() {
        let at = HEADER + place * CHILD;
        page[at..at + CHILD].copy_from_slice(&child.to_le_bytes());
    }
}

/// The children that are left of a free tree, in the opposite order.
pub fn free_children(page: &Page) -> Result<Vec<PageNo>> {
    let bytes = page.get(HEADER..HEADER + read_u16(page, 2) * CHILD);
    let bytes = bytes.filter(|bytes| bytes.len() <= CAPACITY);
    bytes
        .ok_or_else(damaged)?
        .chunks(CHILD)
        .map(child_of)
        .collect()
}

/// The next child to take from a free tree, if there are any left.
pub fn last_child(page: &Page) -> Result<Option<PageNo>> {
    Ok(free_children(page)?.pop())
}

/// Takes out the child that [`last_child`] returns.
pub fn remove_last_child(page: &mut Page) -> Result<()> {
    let count = read_u16(page, 2).checked_sub(1).ok_or_else(damaged)?;
    write_u16(page, 2, count);
    let at = HEADER + count * CHILD;
    page.get_mut(at..at + CHILD).ok_or_else(damaged)?.fill(0);
    Ok(())
}

/// Changes the child page at `index`, which is as for [`child`].
pub fn set_child<K: Key>(page: &mut Page, index: usize, child: PageNo) -> Result<()> {
    if index == count(page)? {
        set_link(page, child);
        return Ok(());
    }
    let (_, _, payload) = locate::<K>(page, index)?;
    if payload.len() != 4 {
        return Err(damaged());
    }
    page[payload].copy_from_slice(&child.to_le_bytes());
    Ok(())
}

/// The index of the first cell whose key is not less than `key`.
pub fn search<K: Key>(page: &Page, key: &K) -> Result<usize> {
    search_from(page, key, 0)
}

/// Like [`search`], among the cells from `first` on.
pub fn search_from<K: Key>(page: &Page, key: &K, first: usize) -> Result<usize> {
    let (mut low, mut high) = (first, count(page)?.max(first));
    while low < high {
        let middle = low + (high - low) / 2;
        if key.compare(&cell::<K>(page, middle)?.0).is_gt() {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Ok(low)
}

/// How many bytes are left for cells and their slots.
pub fn free(page: &Page) -> Result<usize> {
    let content = read_u16(page, 4);
    let slots_end = HEADER + count(page)? * SLOT;
    if content < slots_end || content > PAGE_END {
        return Err(damaged());
    }
    Ok(content - slots_end)
}

/// Puts a cell at `index`, moving later ones up. Returns whether there was
/// room for it; if not, the page is unchanged.
pub fn insert<K: Key>(page: &mut Page, index: usize, key: &K, payload: &[u8]) -> Result<bool> {
    let count = count(page)?;
    let content = read_u16(page, 4);
    let slots_end = HEADER + count * SLOT;
    if content < slots_end || content > PAGE_END || index > count {
        return Err(damaged());
    }
    if content - slots_end < cell_size(key, payload.len()) {
        return Ok(false);
    }

    let start = content - key.size() - payload.len();
    key.write(&mut page[start..content], payload.len());
    page[start + key.size()..content].copy_from_slice(payload);

    let slot = HEADER + index * SLOT;
    page.copy_within(slot..slots_end, slot + SLOT);
    write_u16(page, slot, start);
    write_u16(page, 2, count + 1);
    write_u16(page, 4, start);
    Ok(true)
}

/// Gives the cell at `index` another payload, if that has the same length as the one
/// that it has, so that nothing else in the page moves. Returns whether it has.
pub fn set_payload<K: Key>(page: &mut Page, index: usize, payload: &[u8]) -> Result<bool> {
    let (_, _, place) = locate::<K>(page, index)?;
    if place.len() != payload.len() {
        return Ok(false);
    }
    page[place].copy_from_slice(payload);
    Ok(true)
}

/// Takes out the cell at `index`, moving later ones down. The space it took
/// joins the free space, so that is always in one piece.
pub fn remove<K: Key>(page: &mut Page, index: usize) -> Result<()> {
    let (start, _, payload) = locate::<K>(page, index)?;
    take_out(page, index, payload.end - start).ok_or_else(damaged)
}

/// Takes out the cell of `size` bytes at `index`, whatever the keys of the page are.
/// Returns `None`, and leaves the page alone, if it doesn't have such a cell.
pub fn take_out(page: &mut Page, index: usize, size: usize) -> Option<()> {
    let count = read_u16(page, 2);
    let content = read_u16(page, 4);
    let slots_end = HEADER + count * SLOT;
    if index >= count || slots_end > PAGE_END {
        return None;
    }
    let start = read_u16(page, HEADER + index * SLOT);
    if content < slots_end || content > start || start + size > PAGE_END {
        return None;
    }

    page.copy_within(content..start, content + size);
    page[content..content + size].fill(0);
    let slot = HEADER + index * SLOT;
    page.copy_within(slot + SLOT..slots_end, slot);
    write_u16(page, slots_end - SLOT, 0);
    for at in (HEADER..slots_end - SLOT).step_by(SLOT) {
        let cell = read_u16(page, at);
        if cell < start {
            write_u16(page, at, cell + size);
        }
    }
    write_u16(page, 2, count - 1);
    write_u16(page, 4, content + size);
    Some(())
}

/// Takes out the cells at `indexes`, which are in ascending order. The page is then as
/// if [`remove`] had taken them out one by one, but the other cells only move once.
/// Returns their sizes.
pub fn remove_all<K: Key>(page: &mut Page, indexes: &[usize]) -> Result<Vec<usize>> {
    let count = count(page)?;
    let content = read_u16(page, 4);
    let slots_end = HEADER + count * SLOT;
    if content < slots_end {
        return Err(damaged());
    }
    // Where each cell is and how long, in the order of their places.
    let mut cells = Vec::with_capacity(indexes.len());
    for pair in indexes.windows(2) {
        if pair[0] >= pair[1] {
            return Err(damaged());
        }
    }
    for &index in indexes {
        let (start, _, payload) = locate::<K>(page, index)?;
        cells.push((start, payload.end - start));
    }
    let sizes = cells.iter().map(|&(_, size)| size).collect();
    cells.sort_unstable();

    // The cells between two of them move up by the sizes of all above.
    let mut shift = 0;
    for at in (0..cells.len()).rev() {
        let (start, size) = cells[at];
        let below = match at {
            0 => content,
            _ => cells[at - 1].0 + cells[at - 1].1,
        };
        if below > start {
            return Err(damaged());
        }
        shift += size;
        page.copy_within(below..start, below + shift);
    }
    page[content..content + shift].fill(0);

    // What is above each of them, itself included.
    let mut above = cells;
    let mut sum = 0;
    for cell in above.iter_mut().rev() {
        sum += cell.1;
        cell.1 = sum;
    }
    let mut removed = indexes.iter().copied().peekable();
    let mut to = HEADER;
    for index in 0..count {
        if removed.next_if_eq(&index).is_some() {
            continue;
        }
        let cell = read_u16(page, HEADER + index * SLOT);
        let first_above = above.partition_point(|&(start, _)| start < cell);
        let moved = above.get(first_above).map_or(0, |&(_, sizes)| sizes);
        write_u16(page, to, cell + moved);
        to += SLOT;
    }
    page[to..slots_end].fill(0);
    write_u16(page, 2, count - indexes.len());
    write_u16(page, 4, content + shift);
    Ok(sizes)
}
