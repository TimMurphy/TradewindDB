//! The layout of one B+tree page.
//!
//! | Bytes | Contents |
//! | --- | --- |
//! | 0..2 | Kind: 1 for a leaf, 2 for an interior page |
//! | 2..4 | Number of cells |
//! | 4..6 | Offset of the lowest cell |
//! | 6..8 | Unused |
//! | 8..12 | Link: a leaf's next leaf (0 for none), or an interior page's last child |
//! | 12.. | Slots: the offset of each cell as a `u16`, in key order |
//! | 4092.. | The page's checksum, which the pager looks after |
//!
//! Cells fill the page from the checksum towards the slots. A cell is a `u64`
//! key, a `u16` length and that many bytes of payload. In a leaf the payload
//! is the value. In an interior page it is the number of the child page whose
//! keys are no greater than the cell's key; the last child has the rest.
//!
//! Pages come from a file that may be damaged, so every offset is checked.

use super::pager::{PAGE_END, Page, PageNo};
use crate::error::{Error, Result};

const HEADER: usize = 12;
const SLOT: usize = 2;
const CELL_HEADER: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Leaf = 1,
    Interior = 2,
    /// Not part of a tree. The link leads to the next free page.
    Free = 3,
}

/// The space a cell takes up, including its slot.
pub const fn cell_size(payload: usize) -> usize {
    SLOT + CELL_HEADER + payload
}

/// The space a page has for cells and their slots.
pub const CAPACITY: usize = PAGE_END - HEADER;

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

/// Where the payload of cell `index` is, and the cell's key.
fn locate(page: &Page, index: usize) -> Result<(u64, std::ops::Range<usize>)> {
    if index >= count(page)? {
        return Err(damaged());
    }
    let start = read_u16(page, HEADER + index * SLOT);
    let payload = start + CELL_HEADER;
    if start < HEADER || payload > PAGE_END {
        return Err(damaged());
    }
    let mut key = [0; 8];
    key.copy_from_slice(&page[start..start + 8]);
    let end = payload + read_u16(page, start + 8);
    if end > PAGE_END {
        return Err(damaged());
    }
    Ok((u64::from_le_bytes(key), payload..end))
}

/// The key and payload of a cell.
pub fn cell(page: &Page, index: usize) -> Result<(u64, &[u8])> {
    let (key, payload) = locate(page, index)?;
    Ok((key, &page[payload]))
}

/// The child page at `index`, where the index after the last cell stands for
/// the link.
pub fn child(page: &Page, index: usize) -> Result<PageNo> {
    if index == count(page)? {
        return Ok(link(page));
    }
    child_of(cell(page, index)?.1)
}

/// Decodes the payload of an interior page's cell.
pub fn child_of(payload: &[u8]) -> Result<PageNo> {
    let bytes = payload.try_into().map_err(|_| damaged())?;
    Ok(PageNo::from_le_bytes(bytes))
}

/// Changes the child page at `index`, which is as for [`child`].
pub fn set_child(page: &mut Page, index: usize, child: PageNo) -> Result<()> {
    if index == count(page)? {
        set_link(page, child);
        return Ok(());
    }
    let (_, payload) = locate(page, index)?;
    if payload.len() != 4 {
        return Err(damaged());
    }
    page[payload].copy_from_slice(&child.to_le_bytes());
    Ok(())
}

/// The index of the first cell whose key is not less than `key`.
pub fn search(page: &Page, key: u64) -> Result<usize> {
    let (mut low, mut high) = (0, count(page)?);
    while low < high {
        let middle = low + (high - low) / 2;
        if cell(page, middle)?.0 < key {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Ok(low)
}

/// Puts a cell at `index`, moving later ones up. Returns whether there was
/// room for it; if not, the page is unchanged.
pub fn insert(page: &mut Page, index: usize, key: u64, payload: &[u8]) -> Result<bool> {
    let count = count(page)?;
    let content = read_u16(page, 4);
    let slots_end = HEADER + count * SLOT;
    if content < slots_end || content > PAGE_END || index > count {
        return Err(damaged());
    }
    if content - slots_end < cell_size(payload.len()) {
        return Ok(false);
    }

    let start = content - CELL_HEADER - payload.len();
    page[start..start + 8].copy_from_slice(&key.to_le_bytes());
    write_u16(page, start + 8, payload.len());
    page[start + CELL_HEADER..content].copy_from_slice(payload);

    let slot = HEADER + index * SLOT;
    page.copy_within(slot..slots_end, slot + SLOT);
    write_u16(page, slot, start);
    write_u16(page, 2, count + 1);
    write_u16(page, 4, start);
    Ok(true)
}

/// Takes out the cell at `index`, moving later ones down. The space it took
/// joins the free space, so that is always in one piece.
pub fn remove(page: &mut Page, index: usize) -> Result<()> {
    let count = count(page)?;
    let content = read_u16(page, 4);
    let slots_end = HEADER + count * SLOT;
    let (_, payload) = locate(page, index)?;
    let start = payload.start - CELL_HEADER;
    if content < slots_end || content > start {
        return Err(damaged());
    }

    let size = payload.end - start;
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
    Ok(())
}
