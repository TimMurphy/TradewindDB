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

/// Where a leaf leads.
struct Link<K> {
    to: PageNo,
    /// The last key in the leaf.
    after: Option<K>,
}

impl<K: Key> Link<K> {
    fn from(leaf: &Page, cells: &[(K, Vec<u8>)]) -> Link<K> {
        Link {
            to: node::link(leaf),
            after: cells.last().map(|(key, _)| key.clone()),
        }
    }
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
        if self.is_seen(no) {
            self.incomplete = true;
            report(format!("page {no} is used twice"));
            return Ok(None);
        }
        // Also if it can't be read, so that nothing tries again. Any other number leads
        // nowhere, and could be much larger.
        if no < pager.page_count() {
            let place = no as usize / 64;
            if self.seen.len() <= place {
                self.seen.resize(place + 1, 0);
            }
            self.seen[place] |= 1 << (no % 64);
        }
        let page = pager.page(no).map(|page| Box::new(*page));
        let page = or_report(page, no, report)?;
        self.incomplete |= page.is_none();
        Ok(page)
    }

    fn is_seen(&self, no: PageNo) -> bool {
        let bits = self.seen.get(no as usize / 64).unwrap_or(&0);
        bits & 1 << (no % 64) != 0
    }

    /// Goes through all pages of a tree, and calls `visit` for its entries in the
    /// order of their keys. Returns whether the tree is all right.
    ///
    /// If a page above leaves is damaged, it tries to find these through the links from
    /// one to the next. Their entries then come last.
    pub fn walk<K: Key>(
        &mut self,
        pager: &mut Pager,
        root: PageNo,
        report: &dyn Fn(String),
        visit: &mut Visit<'_, K>,
    ) -> Result<bool> {
        let mut is_whole = true;
        // The last leaf and where it leads, unless something after it is damaged.
        let mut before: Option<(PageNo, Link<K>)> = None;
        // Those of the leaves before something that is damaged.
        let mut links = Vec::new();
        let mut left = vec![Next {
            no: root,
            depth: 0,
            after: None,
            last: None,
        }];
        while let Some(next) = left.pop() {
            let no = next.no;
            let Some(page) = self.read(pager, no, report)? else {
                is_whole = false;
                links.extend(before.take().map(|(_, link)| link));
                continue;
            };
            let Some(cells) = or_report(read_cells::<K>(&page, &next), no, report)? else {
                (is_whole, self.incomplete) = (false, true);
                links.extend(before.take().map(|(_, link)| link));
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
            if let Some((leaf, Link { to, .. })) = before
                && to != no
            {
                is_whole = false;
                report(format!("page {leaf} leads to page {to} rather than {no}"));
            }
            before = Some((no, Link::from(&page, &cells)));
            for (key, value) in cells {
                visit(pager, key, &value)?;
            }
        }
        if let Some((leaf, Link { to, .. })) = before
            && to != 0
        {
            is_whole = false;
            report(format!(
                "page {leaf} leads to page {to}, but is the last one"
            ));
        }
        for link in links {
            self.follow(pager, link, report, visit)?;
        }
        Ok(is_whole)
    }

    /// Goes through the leaves from this link on, up to one that has been seen.
    fn follow<K: Key>(
        &mut self,
        pager: &mut Pager,
        mut link: Link<K>,
        report: &dyn Fn(String),
        visit: &mut Visit<'_, K>,
    ) -> Result<()> {
        while link.to != 0 && !self.is_seen(link.to) {
            let place = Next {
                no: link.to,
                // Not the root, which is the only leaf that can be empty.
                depth: 1,
                after: link.after,
                last: None,
            };
            let Some(page) = self.read(pager, place.no, report)? else {
                break;
            };
            let cells = read_cells::<K>(&page, &place).and_then(|cells| {
                let is_leaf = node::kind(&page)? == K::LEAF;
                is_leaf
                    .then_some(cells)
                    .ok_or_else(|| Error::corrupt("a leaf leads to a page of another kind"))
            });
            let Some(cells) = or_report(cells, place.no, report)? else {
                break;
            };
            link = Link::from(&page, &cells);
            for (key, value) in cells {
                visit(pager, key, &value)?;
            }
        }
        Ok(())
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
            let children = node::kind(&page).and_then(|kind| match kind {
                node::Kind::Free => Ok(Vec::new()),
                node::Kind::FreeTree => node::free_children(&page),
                _ => Err(Error::corrupt(format!("page {no} isn't a free one"))),
            });
            let Some(mut left) = or_report(children, no, &in_list)? else {
                self.incomplete = true;
                break;
            };
            no = node::link(&page);
            while let Some(child) = left.pop() {
                let Some(page) = self.read(pager, child, &in_list)? else {
                    continue;
                };
                match or_report(node::children(&page), child, &in_list)? {
                    Some(children) => left.extend(children),
                    None => self.incomplete = true,
                }
            }
        }
        if self.incomplete {
            // They may belong to what couldn't be read.
            return Ok(None);
        }
        let mut lost = (1..pager.page_count()).filter(|&no| !self.is_seen(no));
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
