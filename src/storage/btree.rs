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
        match node::kind(page)? {
            Kind::Leaf => return Ok(no),
            Kind::Interior => {}
            Kind::Free => return Err(Error::corrupt("a tree has a free page")),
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

/// The value of an entry, if it is in the tree.
pub fn get(pager: &mut Pager, root: PageNo, key: u64) -> Result<Option<&[u8]>> {
    let (leaf, index, found) = find(pager, root, key, &mut Vec::new())?;
    match found {
        true => Ok(Some(node::cell(pager.page(leaf)?, index)?.1)),
        false => Ok(None),
    }
}

/// Adds an entry. The key must not be in the tree already.
pub fn insert(pager: &mut Pager, root: PageNo, key: u64, value: &[u8]) -> Result<()> {
    check_size(value)?;
    let mut path = Vec::new();
    let (leaf, index, found) = find(pager, root, key, &mut path)?;
    if found {
        return Err(Error::corrupt(format!("key {key} is already in use")));
    }
    put(pager, root, path, leaf, index, key, value)
}

/// Changes the value of an entry, which must be in the tree.
pub fn replace(pager: &mut Pager, root: PageNo, key: u64, value: &[u8]) -> Result<()> {
    check_size(value)?;
    let mut path = Vec::new();
    let (leaf, index, found) = find(pager, root, key, &mut path)?;
    if !found {
        return Err(missing(key));
    }
    node::remove(pager.page_mut(leaf)?, index)?;
    put(pager, root, path, leaf, index, key, value)
}

/// Takes an entry, which must be there, out of the tree. Pages that this
/// leaves empty become free, except for the root.
pub fn remove(pager: &mut Pager, root: PageNo, key: u64) -> Result<()> {
    let mut path = Vec::new();
    let (leaf, index, found) = find(pager, root, key, &mut path)?;
    if !found {
        return Err(missing(key));
    }
    let page = pager.page_mut(leaf)?;
    node::remove(page, index)?;
    if node::count(page)? > 0 || path.is_empty() {
        return Ok(());
    }

    // Lead the leaf before this one past it.
    let next = node::link(page);
    if let Some(previous) = previous_leaf(pager, &path)? {
        let page = pager.page_mut(previous)?;
        if node::link(page) != leaf {
            return Err(Error::corrupt("a leaf has the wrong link"));
        }
        node::set_link(page, next);
    }
    pager.free(leaf)?;

    // Take the page out of its parent. If it was the only child, the parent
    // is empty too, and so on.
    while let Some((parent, index)) = path.pop() {
        let page = pager.page_mut(parent)?;
        let count = node::count(page)?;
        if count > 0 {
            if index < count {
                return node::remove(page, index);
            }
            // The last child has no cell, so the one before takes its place.
            let last = node::child(page, count - 1)?;
            node::set_link(page, last);
            return node::remove(page, count - 1);
        }
        if path.is_empty() {
            node::init(page, Kind::Leaf, 0);
        } else {
            pager.free(parent)?;
        }
    }
    Ok(())
}

fn missing(key: u64) -> Error {
    Error::corrupt(format!("key {key} is missing"))
}

/// The leaf before the one that `path` leads to, if there is one.
fn previous_leaf(pager: &mut Pager, path: &[Step]) -> Result<Option<PageNo>> {
    let Some(depth) = path.iter().rposition(|&(_, index)| index > 0) else {
        return Ok(None);
    };
    let (no, index) = path[depth];
    let child = node::child(pager.page(no)?, index - 1)?;
    descend(pager, child, &mut path[..=depth].to_vec(), node::count).map(Some)
}

/// Finds the leaf and the index in it where `key` is or belongs, and whether
/// it is there. Adds the steps taken to `path`.
fn find(
    pager: &mut Pager,
    root: PageNo,
    key: u64,
    path: &mut Vec<Step>,
) -> Result<(PageNo, usize, bool)> {
    let leaf = descend(pager, root, path, |page| node::search(page, key))?;
    let page = pager.page(leaf)?;
    let index = node::search(page, key)?;
    let found = index < node::count(page)? && node::cell(page, index)?.0 == key;
    Ok((leaf, index, found))
}

/// Makes sure that a value is small enough for a tree.
pub fn check_size(value: &[u8]) -> Result<()> {
    if value.len() > MAX_VALUE {
        return Err(Error::Limit(format!(
            "a row takes {} bytes, but the most allowed is {MAX_VALUE}",
            value.len()
        )));
    }
    Ok(())
}

/// Puts an entry in the place that [`find`] found for it. While a page is
/// full, splits it and inserts the separator between its halves into its
/// parent.
fn put(
    pager: &mut Pager,
    root: PageNo,
    mut path: Vec<Step>,
    leaf: PageNo,
    index: usize,
    key: u64,
    value: &[u8],
) -> Result<()> {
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
        Kind::Free => return Err(Error::corrupt("a tree has a free page")),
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
    use crate::storage::disk::FileId;
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;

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

    /// Checks that every page belongs either to the tree or to the free list,
    /// and to it only once. Returns how many pages the tree has.
    fn check_pages(pager: &mut Pager, root: PageNo) -> usize {
        let mut seen = std::collections::BTreeSet::new();
        let mut todo = vec![root];
        while let Some(no) = todo.pop() {
            assert!(seen.insert(no), "page {no} is used twice");
            let page = pager.page(no).unwrap();
            if node::kind(page).unwrap() == Kind::Interior {
                todo.extend(
                    (0..=node::count(page).unwrap()).map(|i| node::child(page, i).unwrap()),
                );
            }
        }
        let used = seen.len();
        let mut free = pager.first_free();
        while free != 0 {
            assert!(seen.insert(free), "page {free} is free and used");
            let page = pager.page(free).unwrap();
            assert_eq!(node::kind(page).unwrap(), Kind::Free);
            free = node::link(page);
        }
        assert_eq!(
            seen.len() + 1,
            pager.page_count() as usize,
            "a page is lost"
        );
        used
    }

    #[test]
    fn random_changes() {
        for (seed, max_value) in [(1, 20), (2, 300), (3, MAX_VALUE as u64)] {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
            let root = create(&mut pager).unwrap();
            pager.set_catalog_root(root);
            let mut expected = BTreeMap::new();
            for round in 0..12 {
                // Out of 10 changes. The tree grows, then shrinks.
                let removing = [2, 5, 9][round % 3];
                for _ in 0..3000 {
                    let key = random.below(3000);
                    let value = vec![key as u8; random.below(max_value + 1) as usize];
                    let exists = expected.contains_key(&key);
                    if random.below(10) < removing {
                        let result = remove(&mut pager, root, key);
                        assert_eq!(result.is_ok(), exists);
                        expected.remove(&key);
                    } else {
                        let change = if exists { replace } else { insert };
                        change(&mut pager, root, key, &value).unwrap();
                        expected.insert(key, value);
                    }
                }
                check_pages(&mut pager, root);
                assert!(contents(&mut pager, root) == expected);
                let last = last_key(&mut pager, root).unwrap();
                assert_eq!(last, expected.keys().last().copied());
                if round % 2 == 0 {
                    pager.commit().unwrap();
                    drop(pager);
                    pager = Pager::open(Box::new(disk.clone())).unwrap();
                }
            }
        }
    }

    #[test]
    fn removing_everything_frees_the_pages() {
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create(&mut pager).unwrap();
        pager.set_catalog_root(root);
        let mut keys: Vec<u64> = (0..20_000).collect();
        let mut size = None;
        for order in 0..4 {
            for key in 0..20_000 {
                insert(&mut pager, root, key, &[1; 50]).unwrap();
            }
            assert_eq!(*size.get_or_insert(pager.page_count()), pager.page_count());
            assert!(check_pages(&mut pager, root) > 300);
            match order {
                0 => {}
                1 => keys.reverse(),
                _ => Random::new(order).shuffle(&mut keys),
            }
            for &key in &keys {
                remove(&mut pager, root, key).unwrap();
            }
            assert_eq!(check_pages(&mut pager, root), 1);
            assert!(contents(&mut pager, root).is_empty());
            pager.commit().unwrap();
        }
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
