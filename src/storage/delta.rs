//! What a commit changed in a page, for the log: much less than the page if the commit
//! changed a row or two.
//!
//! The changes are a list of steps that turn the version of the page before the commit
//! into the one after it, apart from the page's checksum, which they leave out. Each step
//! starts with two `u16`s. The upper 4 bits of the first say what the step does, and the
//! rest is where in the page it does it. The second is a number of bytes.
//!
//! | Step | What follows | What it does |
//! | --- | --- | --- |
//! | 0 | The bytes | Puts them there |
//! | 1 | Nothing | Puts zeros there |
//! | 2 | A `u16`: where from | Moves bytes there from elsewhere in the page |
//! | 3 | Nothing | Takes a cell out of a B+tree page |
//!
//! Moving is for the cells of a B+tree page, which move up when one above them is taken
//! out. Whether something moved is a guess. A wrong guess only makes the changes longer,
//! because what the other steps have to do is found by comparing.
//!
//! In the last kind of step, the first number has the cell's place among the slots of
//! the page as it is by then, and the second is the size of the cell. It does what
//! [`node::take_out`] does. These steps aren't found by comparing: whoever takes the
//! cells out says so, with [`removals`].

use super::node;
use super::pager::{PAGE_END, PAGE_SIZE, Page};

/// The most bytes that the changes to a page may take. Beyond that, the whole page is
/// hardly slower to write, and faster to read.
pub const MAX: usize = 1024;

const PUT: usize = 0;
const ZERO: usize = 1;
const MOVE: usize = 2;
const REMOVE: usize = 3;

/// The size of a step without its bytes.
const STEP: usize = 4;
/// Changes that are closer together than this are put there as one, which is shorter than
/// two steps.
const GAP: usize = 8;
/// From how many bytes on it is worth looking for cells that moved.
const LONG: usize = 96;
/// The fewest bytes that are worth moving.
const MOVED: usize = 32;
/// How many bytes are looked for to find out how far something moved.
const PROBE: usize = 8;

/// Appends the changes that turn `base` into `page` to `out`. Returns `false` if they
/// would be longer than [`MAX`]. Then `out` has something unfinished.
pub fn encode(base: &Page, page: &Page, out: &mut Vec<u8>) -> bool {
    let start = out.len();
    let mut runs = Vec::new();
    let plain = differences(base, page, &mut runs);
    let longest = runs.iter().max_by_key(|(from, to)| to - from);
    if plain > LONG
        && let Some(&(from, to)) = longest
        && let Some((from, to, length)) = moved(base, page, from, to)
    {
        let mut with_move = *base;
        with_move.copy_within(from..from + length, to);
        let mut rest = Vec::new();
        if differences(&with_move, page, &mut rest) + STEP + 2 < plain {
            step(out, MOVE, to, length);
            out.extend_from_slice(&(from as u16).to_le_bytes());
            runs = rest;
        }
    }
    for (from, to) in runs {
        let bytes = &page[from..to];
        if bytes.len() >= GAP && bytes.iter().all(|&byte| byte == 0) {
            step(out, ZERO, from, bytes.len());
        } else {
            step(out, PUT, from, bytes.len());
            out.extend_from_slice(bytes);
        }
        if out.len() - start > MAX {
            return false;
        }
    }
    out.len() - start <= MAX
}

/// Appends the changes that take cells out of a B+tree page, one after the other: for
/// each its place among the slots by then, and its size. Returns `false` if they would
/// be longer than [`MAX`].
pub fn removals(cells: &[(u16, u16)], out: &mut Vec<u8>) -> bool {
    if cells.len() * STEP > MAX {
        return false;
    }
    for &(index, size) in cells {
        step(out, REMOVE, usize::from(index), usize::from(size));
    }
    true
}

fn step(out: &mut Vec<u8>, kind: usize, at: usize, length: usize) {
    out.extend_from_slice(&((kind << 12 | at) as u16).to_le_bytes());
    out.extend_from_slice(&(length as u16).to_le_bytes());
}

/// Finds where two pages differ, apart from their checksums: the starts and ends of the
/// parts, in order. Returns how many bytes it takes to put them there.
fn differences(old: &Page, new: &Page, runs: &mut Vec<(usize, usize)>) -> usize {
    let mut add = |from: usize, to: usize| match runs.last_mut() {
        Some(last) if from < last.1 + GAP => last.1 = to,
        _ => runs.push((from, to)),
    };
    let (old_words, old_rest) = old[..PAGE_END].as_chunks::<8>();
    let (new_words, new_rest) = new[..PAGE_END].as_chunks::<8>();
    for (index, (old, new)) in old_words.iter().zip(new_words).enumerate() {
        let differing = u64::from_le_bytes(*old) ^ u64::from_le_bytes(*new);
        if differing != 0 {
            let first = differing.trailing_zeros() as usize / 8;
            let last = 7 - differing.leading_zeros() as usize / 8;
            add(index * 8 + first, index * 8 + last + 1);
        }
    }
    let rest = old_words.len() * 8;
    for (index, (old, new)) in old_rest.iter().zip(new_rest).enumerate() {
        if old != new {
            add(rest + index, rest + index + 1);
        }
    }
    runs.iter().map(|(from, to)| STEP + to - from).sum()
}

/// If a part of a page that has changed seems to be what was below it before, moved up,
/// returns where that was, where it is now, and how many bytes of it are the same. The
/// part starts at `from` and ends before `to`.
fn moved(base: &Page, page: &Page, from: usize, to: usize) -> Option<(usize, usize, usize)> {
    if to - from < MOVED + PROBE {
        return None;
    }
    // What moved ends where the changes end, because what was above it stayed.
    let probe: [u8; PROBE] = *page[to - PROBE..to].first_chunk()?;
    // The nearest place first, because it moved by the size of a cell.
    let places = (from..to - PROBE).rev();
    let was = { places }.find(|&at| base[at..at + PROBE] == probe)?;
    let distance = to - PROBE - was;
    let (old, new) = (base[..to - distance].iter(), page[..to].iter());
    let same = old.rev().zip(new.rev()).take_while(|(old, new)| old == new);
    let length = same.count();
    (length >= MOVED).then_some((to - distance - length, to - length, length))
}

/// Makes the changes to the version of a page that they are for. Returns `None` if they
/// aren't valid. Then the page has something unfinished.
pub fn apply(page: &mut Page, mut changes: &[u8]) -> Option<()> {
    let take = |changes: &mut &[u8]| {
        let (number, rest) = changes.split_first_chunk::<2>()?;
        *changes = rest;
        Some(usize::from(u16::from_le_bytes(*number)))
    };
    while !changes.is_empty() {
        let first = take(&mut changes)?;
        let (kind, at) = (first >> 12, first & 0xFFF);
        let length = take(&mut changes)?;
        if kind == REMOVE {
            node::take_out(page, at, length)?;
            continue;
        }
        let target = page.get_mut(at..at + length)?;
        match kind {
            PUT => {
                let (bytes, rest) = changes.split_at_checked(length)?;
                target.copy_from_slice(bytes);
                changes = rest;
            }
            ZERO => target.fill(0),
            MOVE => {
                let from = take(&mut changes)?;
                if from + length > PAGE_SIZE {
                    return None;
                }
                page.copy_within(from..from + length, at);
            }
            _ => return None,
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::node;
    use crate::testing::Random;

    fn changes(base: &Page, page: &Page) -> Option<Vec<u8>> {
        let mut out = vec![7];
        if !encode(base, page, &mut out) {
            return None;
        }
        let mut applied = *base;
        apply(&mut applied, &out[1..]).unwrap();
        assert_eq!(applied[..PAGE_END], page[..PAGE_END]);
        // The checksum is left alone.
        assert_eq!(applied[PAGE_END..], base[PAGE_END..]);
        Some(out.split_off(1))
    }

    fn leaf(rows: u64) -> Page {
        let mut page = [0; PAGE_SIZE];
        node::init(&mut page, node::Kind::Leaf, 0);
        for key in 0..rows {
            let payload = vec![key as u8; 20 + key as usize % 7];
            assert!(node::insert(&mut page, key as usize, &key, &payload).unwrap());
        }
        page
    }

    #[test]
    fn a_small_change_takes_few_bytes() {
        let base = leaf(100);
        assert_eq!(changes(&base, &base).unwrap(), []);

        let mut added = base;
        assert!(node::insert(&mut added, 100, &100, &[1; 30]).unwrap());
        assert!(changes(&base, &added).unwrap().len() < 70);

        // The slots after it move, but not the cells.
        let mut added = base;
        assert!(node::insert(&mut added, 0, &u64::MAX, &[1; 30]).unwrap());
        assert!(changes(&base, &added).unwrap().len() < 300);

        // The cells below it move up, and their slots change.
        for index in [0, 50, 99] {
            let mut removed = base;
            node::remove::<u64>(&mut removed, index).unwrap();
            let length = changes(&base, &removed).unwrap().len();
            assert!(length < 300, "{index}: {length}");
        }
    }

    /// The cells below it move up, and the new one takes the place of the lowest.
    #[test]
    fn a_cell_that_is_put_back_takes_few_bytes() {
        let base = leaf(100);
        for index in [1, 50, 98] {
            let mut page = base;
            let (_, old) = node::cell::<u64>(&base, index).unwrap();
            let new = vec![200; old.len()];
            node::remove::<u64>(&mut page, index).unwrap();
            assert!(node::insert(&mut page, index, &(index as u64), &new).unwrap());
            let length = changes(&base, &page).unwrap().len();
            assert!(length < 350, "{index}: {length}");
        }
    }

    #[test]
    fn a_checksum_is_not_a_change() {
        let base = leaf(3);
        let mut page = base;
        page[PAGE_END..].fill(9);
        assert_eq!(changes(&base, &page).unwrap(), []);
    }

    #[test]
    fn a_large_change_is_refused() {
        let base = leaf(100);
        let mut other = base;
        for key in 0..50 {
            node::remove::<u64>(&mut other, key).unwrap();
        }
        assert!(changes(&base, &other).is_none());
        assert!(changes(&base, &[0; PAGE_SIZE]).is_some());
        assert!(changes(&[0; PAGE_SIZE], &base).is_none());
    }

    #[test]
    fn random_changes_are_made_again() {
        let mut random = Random::new(5);
        for _ in 0..2000 {
            let mut base = leaf(random.below(100));
            if random.below(4) == 0 {
                for byte in &mut base {
                    *byte = random.below(256) as u8;
                }
            }
            let mut page = base;
            for _ in 0..random.below(6) {
                let count = node::count(&page).unwrap_or(0) as u64;
                match random.below(4) {
                    0 if count > 0 => {
                        let _ = node::remove::<u64>(&mut page, random.below(count) as usize);
                    }
                    1 => {
                        let index = random.below(count + 1) as usize;
                        let payload = vec![3; random.below(60) as usize];
                        let _ = node::insert(&mut page, index, &random.below(1000), &payload);
                    }
                    2 => {
                        let at = random.below(PAGE_SIZE as u64) as usize;
                        let length = random.below(40) as usize;
                        let end = (at + length).min(PAGE_SIZE);
                        page[at..end].fill(random.below(256) as u8);
                    }
                    _ => {
                        let at = random.below(PAGE_END as u64 - 1) as usize;
                        page[at] ^= 1;
                    }
                }
            }
            changes(&base, &page);
        }
    }

    #[test]
    fn invalid_changes_are_refused() {
        let mut page = leaf(3);
        let mut valid = Vec::new();
        step(&mut valid, PUT, 10, 2);
        valid.extend_from_slice(&[1, 2]);
        step(&mut valid, ZERO, 4000, 96);
        step(&mut valid, MOVE, 100, 50);
        valid.extend_from_slice(&200u16.to_le_bytes());
        assert!(apply(&mut page, &valid).is_some());
        for length in 0..valid.len() {
            let whole = [0, 6, 10];
            assert_eq!(
                apply(&mut page, &valid[..length]).is_some(),
                whole.contains(&length),
                "{length}"
            );
        }
        let mut step_of = |kind, at, length| {
            let mut changes = Vec::new();
            step(&mut changes, kind, at, length);
            changes.extend_from_slice(&[0; 2]);
            apply(&mut page, &changes)
        };
        assert!(step_of(4, 0, 0).is_none());
        // There are 3 cells, and none is that long.
        assert!(step_of(REMOVE, 3, 20).is_none());
        assert!(step_of(REMOVE, 0, 4000).is_none());
        assert!(step_of(ZERO, 4000, 97).is_none());
        assert!(step_of(PUT, 4095, 2).is_none());
        assert!(step_of(MOVE, 0, 4097).is_none());
        let mut from_the_end = Vec::new();
        step(&mut from_the_end, MOVE, 0, 10);
        from_the_end.extend_from_slice(&4090u16.to_le_bytes());
        assert!(apply(&mut page, &from_the_end).is_none());
    }

    #[test]
    fn cells_are_taken_out_again() {
        let mut random = Random::new(3);
        for round in 0..300 {
            let base = leaf(1 + random.below(100));
            let count = node::count(&base).unwrap();
            let mut indexes: Vec<usize> = (0..count).collect();
            indexes.retain(|_| random.below(4) == 0 || round % 50 == 0);

            // One after the other, and all at once.
            let mut one_by_one = base;
            let mut cells = Vec::new();
            for (before, &index) in indexes.iter().enumerate() {
                let size = 8 + 2 + node::cell::<u64>(&base, index).unwrap().1.len();
                cells.push(((index - before) as u16, size as u16));
                node::remove::<u64>(&mut one_by_one, index - before).unwrap();
            }
            let mut at_once = base;
            let sizes = node::remove_all::<u64>(&mut at_once, &indexes).unwrap();
            assert!(at_once == one_by_one, "round {round}");
            let sizes: Vec<u16> = sizes.iter().map(|&size| size as u16).collect();
            assert_eq!(sizes, cells.iter().map(|cell| cell.1).collect::<Vec<_>>());

            let mut changes = Vec::new();
            assert!(removals(&cells, &mut changes));
            assert_eq!(changes.len(), 4 * indexes.len());
            let mut applied = base;
            apply(&mut applied, &changes).unwrap();
            assert!(applied == at_once, "round {round}");
        }
        // Too many for one frame.
        assert!(!removals(&[(0, 10); 257], &mut Vec::new()));
        // Not in ascending order.
        let mut page = leaf(10);
        assert!(node::remove_all::<u64>(&mut page, &[3, 3]).is_err());
        assert!(node::remove_all::<u64>(&mut page, &[3, 10]).is_err());
        assert!(page == leaf(10));
    }
}
