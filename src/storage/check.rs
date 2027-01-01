//! Goes through the pages of a file to find damage.
//!
//! Unlike everything else that reads pages, this goes on after it has found some,
//! because there can be more.

use super::btree::{Key, MAX_DEPTH};
use super::node;
use super::pager::{Page, PageNo, Pager};
use crate::error::{Error, Result};

/// The pages that have been seen so far.
#[derive(Default)]
pub struct Pages {
    /// A bit for each page.
    seen: Vec<u64>,
    /// Whether some pages couldn't be read, or lead nowhere. What only they lead to
    /// hasn't been seen then.
    incomplete: bool,
}

/// A page of a tree that is yet to be read.
struct Next<K> {
    no: PageNo,
    depth: usize,
    /// The keys in it are greater than this.
    after: Option<K>,
    /// None of its keys is greater than this.
    last: Option<K>,
}

/// What [`Pages::walk`] does with each entry.
type Visit<'v, K> = dyn FnMut(&mut Pager, K, &[u8]) -> Result<()> + 'v;

/// Returns what was read, or reports that it couldn't be and returns `None`.
fn or_report<T>(result: Result<T>, no: PageNo, report: &dyn Fn(String)) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Error::Corrupt(message)) => {
            report(match message.starts_with("page ") {
                true => message,
                false => format!("page {no}: {message}"),
            });
            Ok(None)
        }
        // A disk can have lost some of its sectors, and the rest is of interest.
        Err(e @ Error::Io(_)) => {
            report(format!("page {no} can't be read: {e}"));
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

impl Pages {
    /// Reads a page that nothing else may have led to.
    fn read(
        &mut self,
        pager: &mut Pager,
        no: PageNo,
        report: &dyn Fn(String),
    ) -> Result<Option<Box<Page>>> {
        let page = pager.page(no).map(|page| Box::new(*page));
        let Some(page) = or_report(page, no, report)? else {
            self.incomplete = true;
            return Ok(None);
        };
        let (place, bit) = (no as usize / 64, 1 << (no % 64));
        if self.seen.len() <= place {
            self.seen.resize(place + 1, 0);
        }
        if self.seen[place] & bit != 0 {
            self.incomplete = true;
            report(format!("page {no} is used twice"));
            return Ok(None);
        }
        self.seen[place] |= bit;
        Ok(Some(page))
    }

    /// Goes through all pages of a tree, and calls `visit` for its entries in the
    /// order of their keys. Returns whether the tree is all right.
    pub fn walk<K: Key>(
        &mut self,
        pager: &mut Pager,
        root: PageNo,
        report: &dyn Fn(String),
        visit: &mut Visit<'_, K>,
    ) -> Result<bool> {
        let mut is_whole = true;
        // The last leaf and where it leads, unless something after it is damaged.
        let mut before: Option<(PageNo, PageNo)> = None;
        let mut left = vec![Next {
            no: root,
            depth: 0,
            after: None,
            last: None,
        }];
        while let Some(next) = left.pop() {
            let no = next.no;
            let Some(page) = self.read(pager, no, report)? else {
                (is_whole, before) = (false, None);
                continue;
            };
            let Some(cells) = or_report(read_cells::<K>(&page, &next), no, report)? else {
                self.incomplete = true;
                (is_whole, before) = (false, None);
                continue;
            };
            if node::kind(&page)? == K::INTERIOR {
                // In the opposite order, so that the first is read next.
                let mut last = next.last;
                let mut child = node::link(&page);
                for (key, payload) in cells.into_iter().rev() {
                    left.push(Next {
                        no: child,
                        depth: next.depth + 1,
                        after: Some(key.clone()),
                        last,
                    });
                    last = Some(key);
                    child = node::child_of(&payload)?;
                }
                left.push(Next {
                    no: child,
                    depth: next.depth + 1,
                    after: next.after,
                    last,
                });
                continue;
            }
            if let Some((leaf, link)) = before
                && link != no
            {
                is_whole = false;
                report(format!("page {leaf} leads to page {link} rather than {no}"));
            }
            before = Some((no, node::link(&page)));
            for (key, value) in cells {
                visit(pager, key, &value)?;
            }
        }
        if let Some((leaf, link)) = before
            && link != 0
        {
            is_whole = false;
            report(format!(
                "page {leaf} leads to page {link}, but is the last one"
            ));
        }
        Ok(is_whole)
    }

    /// The numbers of the pages that have been seen, in ascending order.
    pub fn seen(&self) -> impl Iterator<Item = PageNo> {
        let words = self.seen.iter().enumerate();
        words.flat_map(|(place, &word)| {
            let bits = (0..64).filter(move |bit| word & 1 << bit != 0);
            bits.map(move |bit| place as PageNo * 64 + bit)
        })
    }

    /// Goes through the list of free pages, and then returns how many pages are neither
    /// in it nor in use, and the first of them. To be called once all trees have been
    /// walked.
    pub fn finish(
        mut self,
        pager: &mut Pager,
        report: &dyn Fn(String),
    ) -> Result<Option<(usize, PageNo)>> {
        let mut no = pager.first_free();
        while no != 0 {
            let in_list = |message| report(format!("the list of free pages: {message}"));
            let Some(page) = self.read(pager, no, &in_list)? else {
                break;
            };
            match or_report(node::kind(&page), no, &in_list)? {
                Some(node::Kind::Free) => no = node::link(&page),
                found => {
                    if found.is_some() {
                        in_list(format!("page {no} isn't a free one"));
                    }
                    self.incomplete = true;
                    break;
                }
            }
        }
        if self.incomplete {
            // They may belong to what couldn't be read.
            return Ok(None);
        }
        let is_lost = |&no: &PageNo| {
            let bits = self.seen.get(no as usize / 64).unwrap_or(&0);
            bits & 1 << (no % 64) == 0
        };
        let mut lost = (1..pager.page_count()).filter(is_lost);
        let first = lost.next();
        Ok(first.map(|first| (lost.count() + 1, first)))
    }
}

/// The cells of a page, which has to fit its place in the tree.
fn read_cells<K: Key>(page: &Page, place: &Next<K>) -> Result<Vec<(K, Vec<u8>)>> {
    let kind = node::kind(page)?;
    if kind != K::LEAF && kind != K::INTERIOR {
        return Err(Error::corrupt("a tree has a page of another kind"));
    }
    if kind == K::INTERIOR && place.depth == MAX_DEPTH {
        return Err(Error::corrupt("a tree is too deep"));
    }
    let count = node::count(page)?;
    // Only a tree with no entries has an empty leaf.
    if count == 0 && kind == K::LEAF && place.depth > 0 {
        return Err(Error::corrupt("a leaf is empty"));
    }
    let mut cells: Vec<(K, Vec<u8>)> = Vec::with_capacity(count);
    for index in 0..count {
        let (key, payload) = node::cell::<K>(page, index)?;
        let before = cells.last().map(|(key, _)| key).or(place.after.as_ref());
        if before.is_some_and(|before| before.compare(&key).is_ge())
            || (place.last.as_ref()).is_some_and(|last| last.compare(&key).is_lt())
        {
            return Err(Error::corrupt("keys are out of order"));
        }
        if kind == K::INTERIOR {
            node::child_of(payload)?;
        }
        cells.push((K::to_owned(key), payload.to_vec()));
    }
    Ok(cells)
}
