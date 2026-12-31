//! B+trees that map `u64` keys to byte strings.
//!
//! A tree is identified by its root page, which never moves.

use super::node::{self, Kind};
use super::pager::{Page, PageNo, Pager};
use crate::error::{Error, Result};

/// The largest value a tree can hold. At least four fit in a page, which
/// guarantees that a full page can always be split in two.
pub const MAX_VALUE: usize = 1000;
const _: () = assert!(4 * node::cell_size(MAX_VALUE) <= node::CAPACITY);

/// Deeper than any real tree can be, so going past it means that damaged
/// pages form a loop.
const MAX_DEPTH: usize = 32;

/// Creates an empty tree and returns its root page.
pub fn create(pager: &mut Pager) -> Result<PageNo> {
    let root = pager.allocate()?;
    node::init(pager.page_mut(root)?, Kind::Leaf, 0);
    Ok(root)
}

/// An interior page on the way to a leaf, and the index of the child taken.
type Step = (PageNo, usize);

/// Goes from page `no` down to a leaf, using `choose` to pick a child of each
/// interior page. Returns the leaf, and adds the steps taken to `path`.
fn descend(
    pager: &mut Pager,
    mut no: PageNo,
    path: &mut Vec<Step>,
    choose: impl Fn(&Page) -> Result<usize>,
) -> Result<PageNo> {
    loop {
        let page = pager.page(no)?;
        if node::kind(page)? == Kind::Leaf {
            return Ok(no);
        }
        if path.len() == MAX_DEPTH {
            return Err(Error::corrupt("a tree is too deep"));
        }
        let index = choose(page)?;
        path.push((no, index));
        no = node::child(page, index)?;
    }
}

/// The largest key in the tree.
pub fn last_key(pager: &mut Pager, root: PageNo) -> Result<Option<u64>> {
    let leaf = descend(pager, root, &mut Vec::new(), node::count)?;
    let page = pager.page(leaf)?;
    match node::count(page)? {
        0 => Ok(None),
        count => Ok(Some(node::cell(page, count - 1)?.0)),
    }
}

/// Adds an entry. The key must not be in the tree already.
pub fn insert(pager: &mut Pager, root: PageNo, key: u64, value: &[u8]) -> Result<()> {
    if value.len() > MAX_VALUE {
        return Err(Error::Limit(format!(
            "a row takes {} bytes, but the most allowed is {MAX_VALUE}",
            value.len()
        )));
    }
    let mut path = Vec::new();
    let leaf = descend(pager, root, &mut path, |page| node::search(page, key))?;
    let page = pager.page(leaf)?;
    let index = node::search(page, key)?;
    if index < node::count(page)? && node::cell(page, index)?.0 == key {
        return Err(Error::corrupt(format!("key {key} is already in use")));
    }

    // Insert into the leaf. While a page is full, split it and insert the
    // separator between its halves into its parent.
    let (mut no, mut index, mut key, mut payload) = (leaf, index, key, value.to_vec());
    while !node::insert(pager.page_mut(no)?, index, key, &payload)? {
        let split = split(pager, no, index, key, payload)?;
        let Some((parent, child_index)) = path.pop() else {
            return grow(pager, root, &split);
        };
        // The left half stays where it was. The parent's existing entry has
        // to lead to the right half, and a new one before it to the left.
        node::set_child(pager.page_mut(parent)?, child_index, split.right)?;
        payload = no.to_le_bytes().to_vec();
        (no, index, key) = (parent, child_index, split.separator);
    }
    Ok(())
}

struct Split {
    /// No key in the left half is greater, and every key in the right is.
    separator: u64,
    right: PageNo,
}

/// Splits a full page, adding a cell at `index` on the way. The lower half
/// stays in the page, and the upper half goes to a new one.
fn split(pager: &mut Pager, no: PageNo, index: usize, key: u64, payload: Vec<u8>) -> Result<Split> {
    let page = pager.page(no)?;
    let kind = node::kind(page)?;
    let link = node::link(page);
    let count = node::count(page)?;
    let mut cells = Vec::with_capacity(count + 1);
    for i in 0..count {
        let (key, payload) = node::cell(page, i)?;
        cells.push((key, payload.to_vec()));
    }
    let appending = index == count;
    cells.insert(index, (key, payload));
    // Holds for any undamaged page, and lets both halves be non-empty.
    if cells.len() < 4 {
        return Err(Error::corrupt("a full page has too few cells"));
    }

    // Keys that arrive in ascending order always land at the end. Leaving the
    // left page full then packs the tree tightly.
    let middle = if appending {
        cells.len() - 2
    } else {
        middle(&cells)
    };
    let separator = cells[middle].0;
    let right = pager.allocate()?;
    let (left_link, left_cells) = match kind {
        Kind::Leaf => (right, &cells[..=middle]),
        // The middle cell moves up to the parent, and its child becomes the
        // left page's last one.
        Kind::Interior => (node::child_of(&cells[middle].1)?, &cells[..middle]),
    };
    fill(pager.page_mut(no)?, kind, left_link, left_cells)?;
    fill(pager.page_mut(right)?, kind, link, &cells[middle + 1..])?;
    Ok(Split { separator, right })
}

/// The index of the cell at which half the content has been passed, leaving
/// at least one cell on each side.
fn middle(cells: &[(u64, Vec<u8>)]) -> usize {
    let size = |cell: &(u64, Vec<u8>)| node::cell_size(cell.1.len());
    let total: usize = cells.iter().map(size).sum();
    let mut passed = 0;
    let index = cells.iter().position(|cell| {
        passed += size(cell);
        passed * 2 >= total
    });
    index.unwrap_or(0).clamp(1, cells.len() - 2)
}

fn fill(page: &mut Page, kind: Kind, link: PageNo, cells: &[(u64, Vec<u8>)]) -> Result<()> {
    node::init(page, kind, link);
    for (i, (key, payload)) in cells.iter().enumerate() {
        if !node::insert(page, i, *key, payload)? {
            return Err(Error::corrupt("a page's cells overlap"));
        }
    }
    Ok(())
}

/// Finishes splitting the root, which has to stay where it is: moves the left
/// half to a new page and makes the root the parent of both halves.
fn grow(pager: &mut Pager, root: PageNo, split: &Split) -> Result<()> {
    let left = pager.allocate()?;
    let content = *pager.page(root)?;
    *pager.page_mut(left)? = content;
    let page = pager.page_mut(root)?;
    node::init(page, Kind::Interior, split.right);
    node::insert(page, 0, split.separator, &left.to_le_bytes())?;
    Ok(())
}

/// Reads a tree's entries in key order.
pub struct Cursor {
    leaf: PageNo,
    /// The steps from the root to the leaf.
    path: Vec<Step>,
    /// The index in the leaf of the next entry.
    index: usize,
    last_key: Option<u64>,
}

impl Cursor {
    pub fn new(pager: &mut Pager, root: PageNo) -> Result<Cursor> {
        let mut path = Vec::new();
        let leaf = descend(pager, root, &mut path, |_| Ok(0))?;
        Ok(Cursor {
            leaf,
            path,
            index: 0,
            last_key: None,
        })
    }

    /// Returns the next entry. The tree must not have changed since the
    /// cursor was made.
    pub fn next<'p>(&mut self, pager: &'p mut Pager) -> Result<Option<(u64, &'p [u8])>> {
        while self.index == node::count(pager.page(self.leaf)?)? {
            // Only a tree with no entries has an empty leaf.
            if self.index == 0 && !self.path.is_empty() {
                return Err(Error::corrupt("a leaf is empty"));
            }
            // The link alone would do in an undamaged file. Checking it
            // against the interior pages makes sure that no leaf is missed.
            let link = node::link(pager.page(self.leaf)?);
            let next = self.next_leaf(pager)?;
            if link != next.unwrap_or(0) {
                return Err(Error::corrupt("a leaf has the wrong link"));
            }
            let Some(next) = next else {
                return Ok(None);
            };
            self.leaf = next;
            self.index = 0;
        }
        let (key, value) = node::cell(pager.page(self.leaf)?, self.index)?;
        // This also rules out endless loops among damaged pages.
        if self.last_key.is_some_and(|last| last >= key) {
            return Err(Error::corrupt("keys are out of order"));
        }
        self.last_key = Some(key);
        self.index += 1;
        Ok(Some((key, value)))
    }

    /// Finds the leaf after the current one through the interior pages, and
    /// moves the path to it. At the last leaf, returns `None` and leaves the
    /// path alone.
    fn next_leaf(&mut self, pager: &mut Pager) -> Result<Option<PageNo>> {
        for depth in (0..self.path.len()).rev() {
            let (no, index) = self.path[depth];
            let page = pager.page(no)?;
            if index < node::count(page)? {
                let child = node::child(page, index + 1)?;
                self.path.truncate(depth);
                self.path.push((no, index + 1));
                return descend(pager, child, &mut self.path, |_| Ok(0)).map(Some);
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::sim_disk::SimDisk;
    use crate::storage::disk::FileId;
    use crate::test_util::Random;

    fn contents(pager: &mut Pager, root: PageNo) -> BTreeMap<u64, Vec<u8>> {
        let mut cursor = Cursor::new(pager, root).unwrap();
        let mut entries = BTreeMap::new();
        while let Some((key, value)) = cursor.next(pager).unwrap() {
            entries.insert(key, value.to_vec());
        }
        entries
    }

    /// Inserts `keys` in order, and checks the tree against a `BTreeMap`
    /// before and after reopening the file. Returns the number of pages.
    fn check(keys: &[u64], max_value: u64) -> u64 {
        let mut random = Random::new(7);
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create(&mut pager).unwrap();
        pager.set_catalog_root(root);
        let mut expected = BTreeMap::new();
        for &key in keys {
            let value = vec![key as u8; random.below(max_value + 1) as usize];
            insert(&mut pager, root, key, &value).unwrap();
            expected.insert(key, value);
        }
        assert!(contents(&mut pager, root) == expected);
        assert_eq!(
            last_key(&mut pager, root).unwrap(),
            expected.keys().last().copied()
        );
        // Descending by key, not along the leaf links, finds every entry.
        for &key in keys {
            let duplicate = insert(&mut pager, root, key, &[]);
            assert!(matches!(duplicate, Err(Error::Corrupt(_))), "{key}");
        }

        pager.commit().unwrap();
        drop(pager);
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        assert!(contents(&mut pager, root) == expected);
        disk.content(FileId::Main).len() as u64 / 4096
    }

    #[test]
    fn empty() {
        assert_eq!(check(&[], 0), 2);
    }

    #[test]
    fn ascending_keys_fill_pages() {
        let keys: Vec<u64> = (1..=50_000).collect();
        let pages = check(&keys, 100);
        // The average cell takes 62 bytes, so 50,000 need about 760 pages.
        assert!(pages < 850, "{pages} pages");
    }

    #[test]
    fn descending_keys() {
        let keys: Vec<u64> = (1..=50_000).rev().collect();
        check(&keys, 100);
    }

    #[test]
    fn shuffled_keys() {
        let mut random = Random::new(1);
        let mut keys: Vec<u64> = (0..50_000).map(|i| i * 3).collect();
        random.shuffle(&mut keys);
        check(&keys, 100);
        check(&keys[..10_000], MAX_VALUE as u64);
        check(&keys, 0);
    }

    #[test]
    fn extreme_keys() {
        check(&[u64::MAX, 0, 5], 10);
    }

    #[test]
    fn wrong_leaf_links_are_noticed() {
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create(&mut pager).unwrap();
        for key in 0..20 {
            insert(&mut pager, root, key, &[0; MAX_VALUE]).unwrap();
        }
        let first = Cursor::new(&mut pager, root).unwrap().leaf;
        let second = node::link(pager.page(first).unwrap());
        let third = node::link(pager.page(second).unwrap());
        assert_ne!(third, 0);
        for link in [0, first, third] {
            node::set_link(pager.page_mut(first).unwrap(), link);
            let mut cursor = Cursor::new(&mut pager, root).unwrap();
            let error = loop {
                match cursor.next(&mut pager) {
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("link {link} went unnoticed"),
                    Err(e) => break e,
                }
            };
            assert!(matches!(error, Error::Corrupt(_)));
        }
    }

    #[test]
    fn value_size_limit() {
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create(&mut pager).unwrap();
        insert(&mut pager, root, 1, &[0; MAX_VALUE]).unwrap();
        let result = insert(&mut pager, root, 2, &[0; MAX_VALUE + 1]);
        assert!(matches!(result, Err(Error::Limit(_))));
    }
}
