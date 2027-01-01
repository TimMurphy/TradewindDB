//! B+trees that map keys to byte strings. A table's rows have `u64` keys, and
//! the entries of an index have byte strings. See [`Key`].
//!
//! A tree is identified by its root page, which never moves. An index gets another tree
//! when it is built again.

use super::check::Pages;
use super::node;
pub use super::node::Key;
use super::pager::{Page, PageNo, Pager};
use crate::error::{Error, Result};

/// Deeper than any real tree can be, so going past it means that damaged
/// pages form a loop.
pub const MAX_DEPTH: usize = 32;

/// Creates an empty tree and returns its root page.
pub fn create<K: Key>(pager: &mut Pager) -> Result<PageNo> {
    let root = pager.allocate()?;
    node::init(pager.page_mut(root)?, K::LEAF, 0);
    Ok(root)
}

/// An interior page on the way to a leaf, and the index of the child taken.
type Step = (PageNo, usize);

/// Goes from page `no` down to a leaf, using `choose` to pick a child of each
/// interior page. Returns the leaf, and adds the steps taken to `path`.
fn descend<K: Key>(
    pager: &mut Pager,
    mut no: PageNo,
    path: &mut Vec<Step>,
    choose: impl Fn(&Page) -> Result<usize>,
) -> Result<PageNo> {
    loop {
        let page = pager.page(no)?;
        let kind = node::kind(page)?;
        if kind == K::LEAF {
            return Ok(no);
        }
        if kind != K::INTERIOR {
            return Err(wrong_kind());
        }
        if path.len() == MAX_DEPTH {
            return Err(Error::corrupt("a tree is too deep"));
        }
        let index = choose(page)?;
        path.push((no, index));
        no = node::child::<K>(page, index)?;
    }
}

fn wrong_kind() -> Error {
    Error::corrupt("a tree has a page of another kind")
}

/// About how many leaves a tree has, judging by the pages on the way to one in
/// the middle. It can be wrong by a factor of two or so.
pub fn estimate_leaves<K: Key>(pager: &mut Pager, root: PageNo) -> Result<u64> {
    let mut path = Vec::new();
    descend::<K>(pager, root, &mut path, |page| Ok(node::count(page)? / 2))?;
    let mut leaves: u64 = 1;
    for (no, _) in path {
        leaves = leaves.saturating_mul(node::count(pager.page(no)?)? as u64 + 1);
    }
    Ok(leaves)
}

/// About how many entries a tree has, in the same way.
pub fn estimate_entries<K: Key>(pager: &mut Pager, root: PageNo) -> Result<u64> {
    let leaves = estimate_leaves::<K>(pager, root)?;
    let leaf = descend::<K>(pager, root, &mut Vec::new(), |page| {
        Ok(node::count(page)? / 2)
    })?;
    Ok(leaves.saturating_mul(node::count(pager.page(leaf)?)? as u64))
}

/// The largest key in the tree.
pub fn last_key<K: Key>(pager: &mut Pager, root: PageNo) -> Result<Option<K>> {
    let leaf = descend::<K>(pager, root, &mut Vec::new(), node::count)?;
    let page = pager.page(leaf)?;
    match node::count(page)? {
        0 => Ok(None),
        count => Ok(Some(K::to_owned(node::cell::<K>(page, count - 1)?.0))),
    }
}

/// The value of an entry, if it is in the tree.
pub fn get<'p, K: Key>(pager: &'p mut Pager, root: PageNo, key: &K) -> Result<Option<&'p [u8]>> {
    let (leaf, index, found) = find(pager, root, key, &mut Vec::new())?;
    match found {
        true => Ok(Some(node::cell::<K>(pager.page(leaf)?, index)?.1)),
        false => Ok(None),
    }
}

/// Adds an entry. The key must not be in the tree already.
pub fn insert<K: Key>(pager: &mut Pager, root: PageNo, key: &K, value: &[u8]) -> Result<()> {
    if !insert_new(pager, root, key, value)? {
        return Err(Error::corrupt(format!(
            "{} is already in use",
            key.describe()
        )));
    }
    Ok(())
}

/// Adds an entry, unless the key is in the tree already. Returns whether it
/// has been added.
pub fn insert_new<K: Key>(pager: &mut Pager, root: PageNo, key: &K, value: &[u8]) -> Result<bool> {
    key.check_size(value)?;
    let mut path = Vec::new();
    let (leaf, index, found) = find(pager, root, key, &mut path)?;
    if !found {
        put(pager, root, path, leaf, index, key, value)?;
    }
    Ok(!found)
}

/// Changes the value of an entry, which must be in the tree.
pub fn replace<K: Key>(pager: &mut Pager, root: PageNo, key: &K, value: &[u8]) -> Result<()> {
    key.check_size(value)?;
    let mut path = Vec::new();
    let (leaf, index, found) = find(pager, root, key, &mut path)?;
    if !found {
        return Err(missing(key));
    }
    node::remove::<K>(pager.page_mut(leaf)?, index)?;
    put(pager, root, path, leaf, index, key, value)
}

/// Takes an entry, which must be there, out of the tree. Pages that this
/// leaves empty become free, except for the root.
pub fn remove<K: Key>(pager: &mut Pager, root: PageNo, key: &K) -> Result<()> {
    let mut path = Vec::new();
    let (leaf, index, found) = find(pager, root, key, &mut path)?;
    if !found {
        return Err(missing(key));
    }
    let page = pager.page_mut(leaf)?;
    node::remove::<K>(page, index)?;
    if node::count(page)? > 0 || path.is_empty() {
        return Ok(());
    }

    // Lead the leaf before this one past it.
    let next = node::link(page);
    if let Some(previous) = previous_leaf::<K>(pager, &path)? {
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
                return node::remove::<K>(page, index);
            }
            // The last child has no cell, so the one before takes its place.
            let last = node::child::<K>(page, count - 1)?;
            node::set_link(page, last);
            return node::remove::<K>(page, count - 1);
        }
        if path.is_empty() {
            node::init(page, K::LEAF, 0);
        } else {
            pager.free(parent)?;
        }
    }
    Ok(())
}

fn missing<K: Key>(key: &K) -> Error {
    Error::corrupt(format!("{} is missing", key.describe()))
}

/// The leaf before the one that `path` leads to, if there is one.
fn previous_leaf<K: Key>(pager: &mut Pager, path: &[Step]) -> Result<Option<PageNo>> {
    let Some(depth) = path.iter().rposition(|&(_, index)| index > 0) else {
        return Ok(None);
    };
    let (no, index) = path[depth];
    let child = node::child::<K>(pager.page(no)?, index - 1)?;
    descend::<K>(pager, child, &mut path[..=depth].to_vec(), node::count).map(Some)
}

/// Finds the leaf and the index in it where `key` is or belongs, and whether
/// it is there. Adds the steps taken to `path`.
fn find<K: Key>(
    pager: &mut Pager,
    root: PageNo,
    key: &K,
    path: &mut Vec<Step>,
) -> Result<(PageNo, usize, bool)> {
    let leaf = descend::<K>(pager, root, path, |page| node::search(page, key))?;
    let page = pager.page(leaf)?;
    let index = node::search(page, key)?;
    let found = index < node::count(page)? && key.compare(&node::cell::<K>(page, index)?.0).is_eq();
    Ok((leaf, index, found))
}

/// Frees all pages of a tree, the root included. This reads them all, but changes only the
/// root, however large the tree is. If the tree is damaged, this frees
/// none of them, because some may belong to another one. They are lost then, until the
/// database is compacted.
pub fn destroy<K: Key>(pager: &mut Pager, root: PageNo) -> Result<()> {
    // The disk may only have failed once.
    for _ in 0..2 {
        let mut pages = Pages::default();
        if pages.walk::<K>(pager, root, &|_| {}, &mut |_, _, _| Ok(()))? {
            return pager.free_tree(root);
        }
    }
    Ok(())
}

/// Makes sure that a row is small enough for a table's tree.
pub fn check_size(row: &[u8]) -> Result<()> {
    0u64.check_size(row)
}

/// Puts an entry in the place that [`find`] found for it. While a page is
/// full, splits it and inserts the separator between its halves into its
/// parent.
fn put<K: Key>(
    pager: &mut Pager,
    root: PageNo,
    mut path: Vec<Step>,
    leaf: PageNo,
    index: usize,
    key: &K,
    value: &[u8],
) -> Result<()> {
    let (mut no, mut index, mut key, mut payload) = (leaf, index, key.clone(), value.to_vec());
    while !node::insert(pager.page_mut(no)?, index, &key, &payload)? {
        let split = split(pager, no, index, key, payload)?;
        let Some((parent, child_index)) = path.pop() else {
            return grow(pager, root, &split);
        };
        // The left half stays where it was. The parent's existing entry has
        // to lead to the right half, and a new one before it to the left.
        node::set_child::<K>(pager.page_mut(parent)?, child_index, split.right)?;
        payload = no.to_le_bytes().to_vec();
        (no, index, key) = (parent, child_index, split.separator);
    }
    Ok(())
}

struct Split<K> {
    /// No key in the left half is greater, and every key in the right is.
    separator: K,
    right: PageNo,
}

/// Splits a full page, adding a cell at `index` on the way. The lower half
/// stays in the page, and the upper half goes to a new one.
fn split<K: Key>(
    pager: &mut Pager,
    no: PageNo,
    index: usize,
    key: K,
    payload: Vec<u8>,
) -> Result<Split<K>> {
    let page = pager.page(no)?;
    let kind = node::kind(page)?;
    let link = node::link(page);
    let count = node::count(page)?;
    let mut cells = Vec::with_capacity(count + 1);
    for i in 0..count {
        let (key, payload) = node::cell::<K>(page, i)?;
        cells.push((K::to_owned(key), payload.to_vec()));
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
    let separator = cells[middle].0.clone();
    let right = pager.allocate()?;
    let (left_link, left_cells) = if kind == K::LEAF {
        (right, &cells[..=middle])
    } else if kind == K::INTERIOR {
        // The middle cell moves up to the parent, and its child becomes the
        // left page's last one.
        (node::child_of(&cells[middle].1)?, &cells[..middle])
    } else {
        return Err(wrong_kind());
    };
    fill(pager.page_mut(no)?, kind, left_link, left_cells)?;
    fill(pager.page_mut(right)?, kind, link, &cells[middle + 1..])?;
    Ok(Split { separator, right })
}

/// The index of the cell at which half the content has been passed, leaving
/// at least one cell on each side.
fn middle<K: Key>(cells: &[(K, Vec<u8>)]) -> usize {
    let size = |cell: &(K, Vec<u8>)| node::cell_size(&cell.0, cell.1.len());
    let total: usize = cells.iter().map(size).sum();
    let mut passed = 0;
    let index = cells.iter().position(|cell| {
        passed += size(cell);
        passed * 2 >= total
    });
    index.unwrap_or(0).clamp(1, cells.len() - 2)
}

fn fill<K: Key>(
    page: &mut Page,
    kind: node::Kind,
    link: PageNo,
    cells: &[(K, Vec<u8>)],
) -> Result<()> {
    node::init(page, kind, link);
    for (i, (key, payload)) in cells.iter().enumerate() {
        if !node::insert(page, i, key, payload)? {
            return Err(Error::corrupt("a page's cells overlap"));
        }
    }
    Ok(())
}

/// Finishes splitting the root, which has to stay where it is: moves the left
/// half to a new page and makes the root the parent of both halves.
fn grow<K: Key>(pager: &mut Pager, root: PageNo, split: &Split<K>) -> Result<()> {
    let left = pager.allocate()?;
    let content = *pager.page(root)?;
    *pager.page_mut(left)? = content;
    let page = pager.page_mut(root)?;
    node::init(page, K::INTERIOR, split.right);
    node::insert(page, 0, &split.separator, &left.to_le_bytes())?;
    Ok(())
}

/// Reads a tree's entries in key order, or in the opposite one, but only one of
/// these.
pub struct Cursor<K> {
    leaf: PageNo,
    /// The steps from the root to the leaf.
    path: Vec<Step>,
    /// The index in the leaf of the next entry.
    index: usize,
    last_key: Option<K>,
}

impl<K: Key> Cursor<K> {
    pub fn new(pager: &mut Pager, root: PageNo) -> Result<Cursor<K>> {
        let mut path = Vec::new();
        let leaf = descend::<K>(pager, root, &mut path, |_| Ok(0))?;
        Ok(Cursor {
            leaf,
            path,
            index: 0,
            last_key: None,
        })
    }

    /// Starts at the first entry whose key isn't less than `key`.
    pub fn at(pager: &mut Pager, root: PageNo, key: &K) -> Result<Cursor<K>> {
        let mut path = Vec::new();
        // If that is in the next leaf, `next` goes there.
        let (leaf, index, _) = find(pager, root, key, &mut path)?;
        Ok(Cursor {
            leaf,
            path,
            index,
            last_key: None,
        })
    }

    /// Starts after the last entry whose key is less than `key`, or after the
    /// last one of all, for [`Cursor::previous`].
    pub fn before(pager: &mut Pager, root: PageNo, key: Option<&K>) -> Result<Cursor<K>> {
        let mut path = Vec::new();
        let (leaf, index) = match key {
            Some(key) => {
                let (leaf, index, _) = find(pager, root, key, &mut path)?;
                (leaf, index)
            }
            None => {
                let leaf = descend::<K>(pager, root, &mut path, node::count)?;
                (leaf, node::count(pager.page(leaf)?)?)
            }
        };
        Ok(Cursor {
            leaf,
            path,
            index,
            last_key: None,
        })
    }

    /// Returns the entry before the last one. The tree must not have changed
    /// since the cursor was made.
    pub fn previous<'p>(&mut self, pager: &'p mut Pager) -> Result<Option<(K::Ref<'p>, &'p [u8])>> {
        while self.index == 0 {
            let Some(previous) = self.previous_leaf(pager)? else {
                return Ok(None);
            };
            let page = pager.page(previous)?;
            if node::link(page) != self.leaf {
                return Err(Error::corrupt("a leaf has the wrong link"));
            }
            self.index = node::count(page)?;
            if self.index == 0 {
                return Err(Error::corrupt("a leaf is empty"));
            }
            self.leaf = previous;
        }
        self.index -= 1;
        let (key, value) = node::cell::<K>(pager.page(self.leaf)?, self.index)?;
        if self
            .last_key
            .as_ref()
            .is_some_and(|last| last.compare(&key).is_le())
        {
            return Err(Error::corrupt("keys are out of order"));
        }
        self.last_key = Some(K::to_owned(key));
        Ok(Some((key, value)))
    }

    /// Like [`Cursor::next_leaf`], for the one before.
    fn previous_leaf(&mut self, pager: &mut Pager) -> Result<Option<PageNo>> {
        for depth in (0..self.path.len()).rev() {
            let (no, index) = self.path[depth];
            if index > 0 {
                let child = node::child::<K>(pager.page(no)?, index - 1)?;
                self.path.truncate(depth);
                self.path.push((no, index - 1));
                return descend::<K>(pager, child, &mut self.path, node::count).map(Some);
            }
        }
        Ok(None)
    }

    /// Returns the next entry. The tree must not have changed since the
    /// cursor was made.
    pub fn next<'p>(&mut self, pager: &'p mut Pager) -> Result<Option<(K::Ref<'p>, &'p [u8])>> {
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
        let (key, value) = node::cell::<K>(pager.page(self.leaf)?, self.index)?;
        // This also rules out endless loops among damaged pages.
        if self
            .last_key
            .as_ref()
            .is_some_and(|last| last.compare(&key).is_ge())
        {
            return Err(Error::corrupt("keys are out of order"));
        }
        self.index += 1;
        self.last_key = Some(K::to_owned(key));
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
                let child = node::child::<K>(page, index + 1)?;
                self.path.truncate(depth);
                self.path.push((no, index + 1));
                return descend::<K>(pager, child, &mut self.path, |_| Ok(0)).map(Some);
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
pub mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;
    use crate::storage::disk::FileId;
    use crate::storage::node::{Kind, MAX_INDEX_VALUE, MAX_KEY, MAX_PIECE, MAX_VALUE, Piece};
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;

    /// Lets a test use both kinds of trees.
    trait TestKey: Key + Ord + std::fmt::Debug {
        const MAX_VALUE: usize;

        /// Makes a key from a number, in the same order.
        fn from_number(number: u64) -> Self;
    }

    impl TestKey for u64 {
        const MAX_VALUE: usize = MAX_VALUE;

        fn from_number(number: u64) -> u64 {
            number
        }
    }

    impl TestKey for Piece {
        const MAX_VALUE: usize = MAX_PIECE;

        fn from_number(number: u64) -> Piece {
            Piece {
                number: number / 5,
                place: (number % 5) as u32,
            }
        }
    }

    /// Of any length up to the limit.
    impl TestKey for Vec<u8> {
        const MAX_VALUE: usize = MAX_INDEX_VALUE;

        fn from_number(number: u64) -> Vec<u8> {
            let mut key = number.to_be_bytes().to_vec();
            let length = match number % 3 {
                0 => MAX_KEY - 8,
                1 => 300,
                _ => 20,
            };
            key.resize(8 + (number / 3 * 37) as usize % (length + 1), 7);
            key
        }
    }

    fn contents<K: TestKey>(pager: &mut Pager, root: PageNo) -> BTreeMap<K, Vec<u8>> {
        let mut cursor = Cursor::<K>::new(pager, root).unwrap();
        let mut entries = BTreeMap::new();
        while let Some((key, value)) = cursor.next(pager).unwrap() {
            entries.insert(K::to_owned(key), value.to_vec());
        }
        // Going back finds the same.
        let mut cursor = Cursor::<K>::before(pager, root, None).unwrap();
        for (key, value) in entries.iter().rev() {
            let (found, found_value) = cursor.previous(pager).unwrap().unwrap();
            assert!(key.compare(&found).is_eq() && value == found_value);
        }
        assert!(cursor.previous(pager).unwrap().is_none());
        entries
    }

    /// Inserts `keys` in order, and checks the tree against a `BTreeMap`
    /// before and after reopening the file. Returns the number of pages.
    fn check<K: TestKey>(keys: &[u64], max_value: u64) -> u64 {
        let mut random = Random::new(7);
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create::<K>(&mut pager).unwrap();
        pager.set_catalog_root(root);
        let mut expected = BTreeMap::new();
        for &key in keys {
            let value = vec![key as u8; random.below(max_value + 1) as usize];
            let key = K::from_number(key);
            insert(&mut pager, root, &key, &value).unwrap();
            expected.insert(key, value);
        }
        assert!(contents(&mut pager, root) == expected);
        assert_eq!(
            last_key::<K>(&mut pager, root).unwrap(),
            expected.keys().last().cloned()
        );
        // Descending by key, not along the leaf links, finds every entry.
        for &key in keys {
            let key = K::from_number(key);
            let duplicate = insert(&mut pager, root, &key, &[]);
            assert!(matches!(duplicate, Err(Error::Corrupt(_))), "{key:?}");
        }

        pager.commit().unwrap();
        drop(pager);
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        assert!(contents(&mut pager, root) == expected);
        disk.content(FileId::Main).len() as u64 / 4096
    }

    /// Adds the pages of a tree to those that are in use.
    pub fn add_pages<K: Key>(
        pager: &mut Pager,
        root: PageNo,
        used: &mut BTreeSet<PageNo>,
    ) -> Result<()> {
        let mut todo = vec![root];
        while let Some(no) = todo.pop() {
            assert!(used.insert(no), "page {no} is used twice");
            let page = pager.page(no)?;
            if node::kind(page)? == K::INTERIOR {
                for index in 0..=node::count(page)? {
                    todo.push(node::child::<K>(page, index)?);
                }
            }
        }
        Ok(())
    }

    /// Checks that every page is either in use or free, and is free only once.
    pub fn check_free_pages(pager: &mut Pager, used: &BTreeSet<PageNo>) -> Result<()> {
        let mut seen = used.clone();
        let mut free = pager.first_free();
        while free != 0 {
            assert!(seen.insert(free), "page {free} is free and used");
            let page = pager.page(free)?;
            let mut left = match node::kind(page)? {
                Kind::Free => Vec::new(),
                Kind::FreeTree => node::free_children(page)?,
                kind => panic!("page {free} is {kind:?}"),
            };
            free = node::link(page);
            while let Some(no) = left.pop() {
                assert!(seen.insert(no), "page {no} is free and used");
                left.extend(node::children(pager.page(no)?)?);
            }
        }
        let count = pager.page_count() as usize;
        assert_eq!(seen.len() + 1, count, "a page is lost");
        Ok(())
    }

    /// Checks the pages of a file with a single tree. Returns how many the tree
    /// has.
    fn check_pages<K: TestKey>(pager: &mut Pager, root: PageNo) -> usize {
        let mut used = BTreeSet::new();
        add_pages::<K>(pager, root, &mut used).unwrap();
        check_free_pages(pager, &used).unwrap();
        used.len()
    }

    /// Puts a tree with three levels into the list of free pages, and takes all pages out
    /// of it again.
    fn free_and_use<K: TestKey>() {
        let mut pager = Pager::open(Box::new(SimDisk::new())).unwrap();
        let kept = create::<u64>(&mut pager).unwrap();
        pager.set_catalog_root(kept);
        let root = create::<K>(&mut pager).unwrap();
        for number in 0..4000 {
            let value = vec![1; <K as TestKey>::MAX_VALUE.min(600)];
            insert(&mut pager, root, &K::from_number(number), &value).unwrap();
        }
        pager.commit().unwrap();
        let child = node::children(pager.page(root).unwrap()).unwrap()[0];
        assert_eq!(node::kind(pager.page(child).unwrap()).unwrap(), K::INTERIOR);

        pager.begin().unwrap();
        pager.start_writing().unwrap();
        destroy::<K>(&mut pager, root).unwrap();
        assert_eq!(pager.changed_pages(), 1);
        pager.commit().unwrap();
        let used = BTreeSet::from([kept]);
        check_free_pages(&mut pager, &used).unwrap();

        let pages = pager.page_count();
        let mut used = used;
        let mut first = None;
        while pager.first_free() != 0 {
            pager.begin().unwrap();
            pager.start_writing().unwrap();
            for _ in 0..100 {
                if pager.first_free() != 0 {
                    let no = pager.allocate().unwrap();
                    first.get_or_insert(no);
                    assert!(used.insert(no), "page {no} is used twice");
                    node::init(pager.page_mut(no).unwrap(), K::LEAF, 0);
                }
            }
            pager.commit().unwrap();
            check_free_pages(&mut pager, &used).unwrap();
        }
        assert_eq!(
            (pager.page_count(), used.len() + 1),
            (pages, pages as usize)
        );
        // The first leaf of all comes first.
        assert!(first < Some(10), "{first:?}");
    }

    /// Many slots can lead to the same cell in a damaged page.
    #[test]
    fn a_page_with_too_many_children_is_damaged() {
        let mut page = [0; crate::storage::pager::PAGE_SIZE];
        node::init(&mut page, Kind::Interior, 1);
        assert!(node::insert(&mut page, 0, &1u64, &2u32.to_le_bytes()).unwrap());
        assert_eq!(node::children(&page).unwrap(), [2, 1]);
        for slot in 1..2000 {
            page.copy_within(12..14, 12 + slot * 2);
        }
        page[2..4].copy_from_slice(&2000u16.to_le_bytes());
        assert!(matches!(node::children(&page), Err(Error::Corrupt(_))));
    }

    #[test]
    fn trees_are_freed_as_a_whole() {
        free_and_use::<u64>();
        free_and_use::<Vec<u8>>();
        free_and_use::<Piece>();
    }

    #[test]
    fn random_changes() {
        for (seed, max_value) in [(1, 20), (2, 300), (3, MAX_VALUE as u64)] {
            change_randomly::<u64>(seed, max_value);
        }
        for seed in 4..7 {
            change_randomly::<Vec<u8>>(seed, MAX_INDEX_VALUE as u64);
        }
        for seed in 7..9 {
            change_randomly::<Piece>(seed, MAX_PIECE as u64);
        }
    }

    fn change_randomly<K: TestKey>(seed: u64, max_value: u64) {
        let mut random = Random::new(seed);
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create::<K>(&mut pager).unwrap();
        pager.set_catalog_root(root);
        let mut expected = BTreeMap::new();
        for round in 0..12 {
            // Out of 10 changes. The tree grows, then shrinks.
            let removing = [2, 5, 9][round % 3];
            for _ in 0..3000 {
                let number = random.below(3000);
                let value = vec![number as u8; random.below(max_value + 1) as usize];
                let key = K::from_number(number);
                let exists = expected.contains_key(&key);
                if random.below(10) < removing {
                    let result = remove(&mut pager, root, &key);
                    assert_eq!(result.is_ok(), exists);
                    expected.remove(&key);
                } else {
                    let change = if exists { replace } else { insert };
                    change(&mut pager, root, &key, &value).unwrap();
                    expected.insert(key, value);
                }
            }
            check_pages::<K>(&mut pager, root);
            assert!(contents(&mut pager, root) == expected);
            let last = last_key::<K>(&mut pager, root).unwrap();
            assert_eq!(last, expected.keys().last().cloned());
            check_lookups(&mut pager, root, &expected, &mut random);
            if round % 2 == 0 {
                pager.commit().unwrap();
                drop(pager);
                pager = Pager::open(Box::new(disk.clone())).unwrap();
            }
        }
    }

    /// Looks for keys that are in the tree, or would be between others.
    fn check_lookups<K: TestKey>(
        pager: &mut Pager,
        root: PageNo,
        expected: &BTreeMap<K, Vec<u8>>,
        random: &mut Random,
    ) {
        for _ in 0..200 {
            let key = K::from_number(random.below(3100));
            let value = get(pager, root, &key).unwrap();
            assert_eq!(value, expected.get(&key).map(Vec::as_slice));
            let mut cursor = Cursor::at(pager, root, &key).unwrap();
            let mut rest = expected.range(key..);
            for _ in 0..30 {
                let found = cursor.next(pager).unwrap();
                let found = found.map(|(key, value)| (K::to_owned(key), value.to_vec()));
                let next = rest.next().map(|(key, value)| (key.clone(), value.clone()));
                assert_eq!(found, next);
                if found.is_none() {
                    break;
                }
            }
        }
    }

    #[test]
    fn removing_everything_frees_the_pages() {
        remove_everything::<u64>(20_000);
        remove_everything::<Vec<u8>>(5_000);
    }

    fn remove_everything<K: TestKey>(count: u64) {
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create::<K>(&mut pager).unwrap();
        pager.set_catalog_root(root);
        let mut keys: Vec<u64> = (0..count).collect();
        let mut size = None;
        for order in 0..4 {
            for key in 0..count {
                let value = vec![1; 50.min(K::MAX_VALUE)];
                insert(&mut pager, root, &K::from_number(key), &value).unwrap();
            }
            assert_eq!(*size.get_or_insert(pager.page_count()), pager.page_count());
            assert!(check_pages::<K>(&mut pager, root) > 300);
            match order {
                0 => {}
                1 => keys.reverse(),
                _ => Random::new(order).shuffle(&mut keys),
            }
            for &key in &keys {
                remove(&mut pager, root, &K::from_number(key)).unwrap();
            }
            assert_eq!(check_pages::<K>(&mut pager, root), 1);
            assert!(contents::<K>(&mut pager, root).is_empty());
            pager.commit().unwrap();
        }
    }

    #[test]
    fn empty() {
        assert_eq!(check::<u64>(&[], 0), 2);
        assert_eq!(check::<Vec<u8>>(&[], 0), 2);
    }

    #[test]
    fn leaves_can_be_estimated() {
        let mut pager = Pager::open(Box::new(SimDisk::new())).unwrap();
        let root = create::<u64>(&mut pager).unwrap();
        for (count, least, most) in [(0, 1, 1), (100, 2, 4), (20_000, 200, 650)] {
            for key in 0..count {
                insert_new(&mut pager, root, &key, &[0; 50]).unwrap();
            }
            let leaves = estimate_leaves::<u64>(&mut pager, root).unwrap();
            assert!((least..=most).contains(&leaves), "{count}: {leaves}");
        }
    }

    #[test]
    fn ascending_keys_fill_pages() {
        let keys: Vec<u64> = (1..=50_000).collect();
        let pages = check::<u64>(&keys, 100);
        // The average cell takes 62 bytes, so 50,000 need about 760 pages.
        assert!(pages < 850, "{pages} pages");
    }

    #[test]
    fn descending_keys() {
        let keys: Vec<u64> = (1..=50_000).rev().collect();
        check::<u64>(&keys, 100);
        check::<Vec<u8>>(&keys[..10_000], 8);
    }

    #[test]
    fn shuffled_keys() {
        let mut random = Random::new(1);
        let mut keys: Vec<u64> = (0..50_000).map(|i| i * 3).collect();
        random.shuffle(&mut keys);
        check::<u64>(&keys, 100);
        check::<u64>(&keys[..10_000], MAX_VALUE as u64);
        check::<u64>(&keys, 0);
        check::<Vec<u8>>(&keys[..10_000], 8);
    }

    #[test]
    fn extreme_keys() {
        check::<u64>(&[u64::MAX, 0, 5], 10);
    }

    #[test]
    fn wrong_leaf_links_are_noticed() {
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create::<u64>(&mut pager).unwrap();
        for key in 0..20u64 {
            insert(&mut pager, root, &key, &[0; MAX_VALUE]).unwrap();
        }
        let first = Cursor::<u64>::new(&mut pager, root).unwrap().leaf;
        let second = node::link(pager.page(first).unwrap());
        let third = node::link(pager.page(second).unwrap());
        assert_ne!(third, 0);
        for link in [0, first, third] {
            node::set_link(pager.page_mut(first).unwrap(), link);
            let mut cursor = Cursor::<u64>::new(&mut pager, root).unwrap();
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
        let root = create::<u64>(&mut pager).unwrap();
        insert(&mut pager, root, &1u64, &[0; MAX_VALUE]).unwrap();
        let result = insert(&mut pager, root, &2u64, &[0; MAX_VALUE + 1]);
        assert!(matches!(result, Err(Error::Limit(_))));

        let root = create::<Vec<u8>>(&mut pager).unwrap();
        insert(&mut pager, root, &vec![0; MAX_KEY], &[0; 8]).unwrap();
        for (key, value) in [(MAX_KEY + 1, 0), (1, MAX_INDEX_VALUE + 1)] {
            let result = insert(&mut pager, root, &vec![1; key], &vec![0; value]);
            assert!(matches!(result, Err(Error::Limit(_))));
        }
    }

    #[test]
    fn a_tree_of_the_wrong_kind_is_noticed() {
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let table = create::<u64>(&mut pager).unwrap();
        let index = create::<Vec<u8>>(&mut pager).unwrap();
        for number in 0..1000 {
            insert(&mut pager, table, &number, &[0; 50]).unwrap();
            insert(&mut pager, index, &Vec::from_number(number), &[]).unwrap();
        }
        let kind = |pager: &mut Pager, no| node::kind(pager.page(no).unwrap()).unwrap();
        assert_eq!(kind(&mut pager, table), Kind::Interior);
        assert_eq!(kind(&mut pager, index), Kind::IndexInterior);
        let expected = wrong_kind().to_string();
        let error = get(&mut pager, index, &1u64).unwrap_err();
        assert_eq!(error.to_string(), expected);
        let error = Cursor::<Vec<u8>>::new(&mut pager, table).err().unwrap();
        assert_eq!(error.to_string(), expected);
    }

    /// Changes random bytes, which a checksum would notice, and uses the tree.
    /// It may give errors or wrong results, but mustn't panic or go on for ever.
    #[test]
    fn damaged_pages_never_panic() {
        damage::<u64>();
        damage::<Vec<u8>>();
    }

    fn damage<K: TestKey>() {
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        let root = create::<K>(&mut pager).unwrap();
        pager.set_catalog_root(root);
        let value = vec![1; K::MAX_VALUE.min(200)];
        for number in 0..300 {
            insert(&mut pager, root, &K::from_number(number * 2), &value).unwrap();
        }
        pager.commit().unwrap();
        let mut errors = 0;
        for seed in 0..3000 {
            let mut random = Random::new(seed);
            pager.start_writing().unwrap();
            for _ in 0..=random.below(4) {
                // Most often the root, which everything goes through.
                let no = match random.below(2) {
                    0 => root,
                    _ => 1 + random.below(u64::from(pager.page_count()) - 1) as PageNo,
                };
                // The header, the slots, or anywhere.
                let end = [12, 60, 4092][random.below(3) as usize];
                let byte = random.below(256) as u8;
                pager.page_mut(no).unwrap()[random.below(end) as usize] = byte;
            }
            let mut failed = false;
            for _ in 0..20 {
                let key = K::from_number(random.below(600));
                failed |= match random.below(4) {
                    0 => get(&mut pager, root, &key).is_err(),
                    1 => insert(&mut pager, root, &key, &value).is_err(),
                    2 => remove(&mut pager, root, &key).is_err(),
                    _ => replace(&mut pager, root, &key, &value).is_err(),
                };
            }
            let mut cursor = Cursor::<K>::new(&mut pager, root);
            while let Ok(cursor) = &mut cursor {
                match cursor.next(&mut pager) {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            errors += u32::from(failed);
            pager.rollback();
        }
        assert!(errors > 1000, "{errors}");
    }
}
