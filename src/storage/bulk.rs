//! Builds trees in a new file from entries that arrive in the order of their keys.
//!
//! Each page is written once, when it is full, so that the trees take up as little
//! space as they can, and memory for only one page of each level.

use super::btree::{Cursor, Key};
use super::node::{self, Kind};
use super::pager::{PAGE_SIZE, Page, PageNo, Pager};
use crate::error::{Error, Result};

/// A tree that is being built.
pub struct Builder<K> {
    leaf: Unfinished,
    /// The key of the last entry.
    last: Option<K>,
    /// The pages above the leaves, the lowest first.
    above: Vec<Level<K>>,
}

struct Unfinished {
    no: PageNo,
    page: Box<Page>,
    count: usize,
}

struct Level<K> {
    page: Unfinished,
    /// The last child, with its last key. It isn't in the page yet, because what comes
    /// last there has no key.
    child: (K, PageNo),
}

impl Unfinished {
    fn new(pager: &mut Pager, kind: Kind) -> Result<Unfinished> {
        let no = pager.allocate_copy()?;
        let mut page = Box::new([0; PAGE_SIZE]);
        node::init(&mut page, kind, 0);
        Ok(Unfinished { no, page, count: 0 })
    }

    /// Adds a cell, unless the page is full.
    fn add<K: Key>(&mut self, key: &K, payload: &[u8]) -> Result<bool> {
        let fits = node::insert(&mut self.page, self.count, key, payload)?;
        self.count += usize::from(fits);
        Ok(fits)
    }

    /// Writes the page, and returns its number.
    fn finish(&mut self, pager: &mut Pager, link: PageNo) -> Result<PageNo> {
        node::set_link(&mut self.page, link);
        pager.write_copy(self.no, &mut self.page)?;
        Ok(self.no)
    }
}

impl<K: Key> Builder<K> {
    pub fn new(pager: &mut Pager) -> Result<Builder<K>> {
        Ok(Builder {
            leaf: Unfinished::new(pager, K::LEAF)?,
            last: None,
            above: Vec::new(),
        })
    }

    /// Adds an entry, whose key has to be greater than all before.
    pub fn add(&mut self, pager: &mut Pager, key: K, value: &[u8]) -> Result<()> {
        key.check_size(value)?;
        if !self.leaf.add(&key, value)? {
            let new = Unfinished::new(pager, K::LEAF)?;
            let link = new.no;
            let full = std::mem::replace(&mut self.leaf, new).finish(pager, link)?;
            let last = self.last.take().ok_or_else(too_large)?;
            self.add_child(pager, 0, last, full)?;
            if !self.leaf.add(&key, value)? {
                return Err(too_large());
            }
        }
        self.last = Some(key);
        Ok(())
    }

    /// Adds a page to the level above it, with its last key.
    fn add_child(
        &mut self,
        pager: &mut Pager,
        mut level: usize,
        mut key: K,
        mut child: PageNo,
    ) -> Result<()> {
        while let Some(above) = self.above.get_mut(level) {
            let (last, no) = std::mem::replace(&mut above.child, (key, child));
            if above.page.add(&last, &no.to_le_bytes())? {
                return Ok(());
            }
            let new = Unfinished::new(pager, K::INTERIOR)?;
            child = std::mem::replace(&mut above.page, new).finish(pager, no)?;
            key = last;
            level += 1;
        }
        self.above.push(Level {
            page: Unfinished::new(pager, K::INTERIOR)?,
            child: (key, child),
        });
        Ok(())
    }

    /// Writes what is left, and returns the root page.
    pub fn finish(mut self, pager: &mut Pager) -> Result<PageNo> {
        let mut no = self.leaf.finish(pager, 0)?;
        let mut level = 0;
        // Each of these can add one above it.
        while level < self.above.len() {
            let last = self.last.clone().ok_or_else(too_large)?;
            self.add_child(pager, level, last, no)?;
            no = self.above[level].page.finish(pager, no)?;
            level += 1;
        }
        Ok(no)
    }
}

fn too_large() -> Error {
    Error::corrupt("an entry doesn't fit in a page")
}

/// Copies a tree, and returns the root page of the copy.
pub fn copy<K: Key>(pager: &mut Pager, root: PageNo) -> Result<PageNo> {
    let mut builder = Builder::<K>::new(pager)?;
    let mut cursor = Cursor::<K>::new(pager, root)?;
    loop {
        let next = cursor.next(pager)?;
        let Some((key, value)) = next.map(|(key, value)| (K::to_owned(key), value.to_vec())) else {
            break;
        };
        builder.add(pager, key, &value)?;
    }
    builder.finish(pager)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::btree;
    use crate::storage::check::Pages;
    use crate::storage::node::{MAX_KEY, MAX_VALUE, Piece};
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;

    /// Copies trees with these numbers of entries, and checks that the copy has the same,
    /// and no more pages than necessary.
    fn check<K: Key + Ord + std::fmt::Debug>(
        counts: impl Iterator<Item = u64>,
        entry: impl Fn(u64, &mut Random) -> (K, Vec<u8>),
    ) {
        for count in counts {
            let mut random = Random::new(count);
            let mut pager = Pager::open(Box::new(SimDisk::new())).unwrap();
            let root = btree::create::<K>(&mut pager).unwrap();
            // What takes the place of the catalog here.
            pager.set_catalog_root(root);
            let mut expected: Vec<_> = (0..count).map(|i| entry(i, &mut random)).collect();
            while let Some(i) = expected.len().checked_sub(1) {
                expected.swap(i, random.below(i as u64 + 1) as usize);
                let (key, value) = expected.pop().unwrap();
                btree::insert(&mut pager, root, &key, &value).unwrap();
            }
            pager.commit().unwrap();
            let read = |pager: &mut Pager| {
                pager.begin().unwrap();
                let root = pager.catalog_root();
                let (mut entries, mut pages) = (Vec::new(), Pages::default());
                let report = |problem| panic!("{count}: {problem}");
                let is_whole = pages.walk::<K>(pager, root, &report, &mut |_, key, value| {
                    entries.push((key, value.to_vec()));
                    Ok(())
                });
                assert!(is_whole.unwrap());
                assert_eq!(pages.finish(pager, &report).unwrap(), None);
                pager.end();
                (entries, pager.page_count())
            };
            let (before, pages) = read(&mut pager);
            assert_eq!(before.len() as u64, count);
            let copied = pager.compact(|pager| copy::<K>(pager, pager.catalog_root()));
            copied.unwrap();
            let (after, compact) = read(&mut pager);
            assert!(before == after, "{count}");
            assert!(
                compact <= pages,
                "{count}: {compact} pages rather than {pages}"
            );
            let size = |(key, value): &(K, Vec<u8>)| node::cell_size(key, value.len());
            let used = before.iter().map(size).sum::<usize>() / node::CAPACITY;
            // Up to a quarter of a page can be left, and there are pages above.
            assert!(
                compact as usize <= used * 3 / 2 + 6,
                "{count}: {compact} for {used}"
            );
            // Keys with other lengths can go into the full pages.
            pager.close().unwrap();
        }
    }

    #[test]
    fn copies_have_the_same_entries() {
        let some = || (0..60).chain((60..3000).step_by(97));
        check(some(), |i, random| {
            let length = random.below(MAX_VALUE as u64 + 1) as usize;
            (i * 3, vec![i as u8; length])
        });
        // Of different lengths, and long enough for several levels.
        check(some(), |i, random| {
            let length = random.below(MAX_KEY as u64 - 20) as usize;
            let key = format!("{:08}{}", i * 7919 % 10_007, "k".repeat(length));
            (key.into_bytes(), vec![1; (i % 2 * 8) as usize])
        });
        check((0..400).step_by(37), |i, _| {
            let key = Piece {
                number: i / 5,
                place: i as u32 % 5,
            };
            (key, vec![1; 1000])
        });
        // All that fits exactly, with many children for each page.
        check([20_000, 100_000].into_iter(), |i, _| (i, Vec::new()));
    }
}
