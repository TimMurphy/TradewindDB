//! Reads and writes the pages of a database.
//!
//! Changed pages stay in memory until [`Pager::commit`] writes them to the
//! log, so [`Pager::rollback`] can undo everything since the last commit. A
//! checkpoint later copies them from the log to the main file. A page is
//! therefore looked for in memory, then in the log, then in the main file.
//!
//! There are two logs, used in turn. Once one is long enough, commits go to
//! the other, and the first is copied. That has to wait for snapshots from
//! before the switch, which may need what the main file has now.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, Hasher, RandomState};

use super::checksum::crc32c;
use super::disk::{Disk, FileId, LOGS};
use super::node;
use super::wal::{Older, Outcome, Wal};
use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
/// Where the part of a page that its user can fill ends. A checksum follows.
pub const PAGE_END: usize = PAGE_SIZE - 4;
pub type Page = [u8; PAGE_SIZE];
pub type PageNo = u32;

const MAGIC: &[u8; 8] = b"TRADEWND";
const VERSION: u32 = 4;
/// The oldest version that can still be opened. It has zeros in place of the
/// fields that were added in version 3. Version 4 added the second log.
const OLDEST_VERSION: u32 = 2;

/// How long a log can get before commits go to the other one.
const CHECKPOINT_SIZE: u64 = 4 * 1024 * 1024;

/// How many unchanged pages to keep in memory (4 MiB).
const CACHE_PAGES: usize = 1024;

/// Where page 0 has its checksum: next to the header rather than at the end.
/// The rest of the page is zeros, so all that matters is in one disk sector,
/// and a crash while writing it leaves either the old header or the new one.
const HEADER_CHECKSUM: usize = 32;

/// The part of page 0 that differs between databases.
///
/// Page 0 holds, in order: the magic bytes, then as `u32`s the format
/// version, the page size, the page count and the catalog's root page, then
/// an id as a `u64`, a checksum, and as `u32`s the first free page and the
/// number of changes to the catalog.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Header {
    page_count: u32,
    /// 0 in a new database, until the catalog has been created.
    catalog_root: PageNo,
    /// Tells apart databases, and versions of one database's main file. It is
    /// random, and every checkpoint changes it.
    id: u64,
    /// The first in the list of unused pages, or 0 if there are none.
    first_free: PageNo,
    /// Changes whenever a table definition does. It wraps around.
    schema_version: u32,
}

impl Header {
    fn encode(self) -> Box<Page> {
        let mut page = Box::new([0; PAGE_SIZE]);
        page[..8].copy_from_slice(MAGIC);
        let fields = [
            VERSION,
            PAGE_SIZE as u32,
            self.page_count,
            self.catalog_root,
        ];
        for (chunk, field) in page[8..].as_chunks_mut::<4>().0.iter_mut().zip(fields) {
            *chunk = field.to_le_bytes();
        }
        page[24..32].copy_from_slice(&self.id.to_le_bytes());
        page[36..40].copy_from_slice(&self.first_free.to_le_bytes());
        page[40..44].copy_from_slice(&self.schema_version.to_le_bytes());
        seal(0, &mut page);
        page
    }

    fn decode(page: &Page) -> Result<Header> {
        if page[..8] != *MAGIC {
            return Err(Error::corrupt("this is not a TradewindDB file"));
        }
        let field = |i: usize| read_u32(page, 8 + i * 4);
        if field(0) == 1 {
            return Err(Error::corrupt(
                "it was made by an early version of TradewindDB, and has to be recreated",
            ));
        }
        if !(OLDEST_VERSION..=VERSION).contains(&field(0)) {
            return Err(Error::corrupt(format!(
                "format version {} is not supported",
                field(0)
            )));
        }
        if field(1) != PAGE_SIZE as u32 {
            return Err(Error::corrupt(format!(
                "page size {} is not supported",
                field(1)
            )));
        }
        check_seal(0, page)?;
        let mut id = [0; 8];
        id.copy_from_slice(&page[24..32]);
        let header = Header {
            page_count: field(2),
            catalog_root: field(3),
            id: u64::from_le_bytes(id),
            first_free: read_u32(page, 36),
            schema_version: read_u32(page, 40),
        };
        if header.catalog_root == 0 || header.catalog_root >= header.page_count {
            return Err(Error::corrupt("the catalog's page number is invalid"));
        }
        Ok(header)
    }
}

fn read_u32(page: &Page, at: usize) -> u32 {
    u32::from_le_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]])
}

/// Where a page's checksum is, and what it should be. It covers the page's
/// number too, so that a page in the wrong place is noticed.
fn checksum(no: PageNo, page: &Page) -> (usize, u32) {
    let at = if no == 0 { HEADER_CHECKSUM } else { PAGE_END };
    let sum = crc32c(&[&no.to_le_bytes(), &page[..at], &page[at + 4..]]);
    (at, sum)
}

/// Puts a page's checksum in place.
pub fn seal(no: PageNo, page: &mut Page) {
    let (at, sum) = checksum(no, page);
    page[at..at + 4].copy_from_slice(&sum.to_le_bytes());
}

fn check_seal(no: PageNo, page: &Page) -> Result<()> {
    let (at, sum) = checksum(no, page);
    if read_u32(page, at) != sum {
        return Err(Error::corrupt(format!("page {no} is damaged")));
    }
    Ok(())
}

/// A random number, from the generator that seeds the standard hash maps.
pub fn random() -> u64 {
    RandomState::new().build_hasher().finish()
}

fn offset(page: PageNo) -> u64 {
    u64::from(page) * PAGE_SIZE as u64
}

pub struct Pager {
    disk: Box<dyn Disk>,
    wal: Wal,
    checkpoint_size: u64,
    header: Header,
    /// The header as of the last commit.
    committed: Header,
    /// Unchanged pages, by number and version. A version is the commit that
    /// wrote the page, or 0 if it is from the main file.
    clean: HashMap<(PageNo, u64), Box<Page>>,
    /// Pages changed since the last commit.
    dirty: BTreeMap<PageNo, Box<Page>>,
    /// Whether the database is new and nothing has been committed yet.
    new: bool,
    /// Set if the state of the files has become unknown.
    failed: bool,
    /// A commit whose state has to stay readable, as for a snapshot.
    #[cfg(test)]
    held: Option<u64>,
}

impl Pager {
    /// Opens a database, or creates it if its file is empty. If the last user
    /// didn't close it properly, this recovers what was committed.
    pub fn open(mut disk: Box<dyn Disk>) -> Result<Pager> {
        let length = disk.length(FileId::Main)?;
        let mut page = [0; PAGE_SIZE];
        let start = length.min(PAGE_SIZE as u64) as usize;
        disk.read(FileId::Main, 0, &mut page[..start])?;
        // Creating a database writes the header last. Without one, the file
        // is empty or its creation was interrupted. By then it has two pages
        // at most, so anything longer is a damaged database instead.
        let new = length <= offset(2)
            && page == [0; PAGE_SIZE]
            && is_unfinished_catalog(disk.as_mut(), length)?;
        let (header, wal) = if new {
            let header = Header {
                page_count: 1,
                catalog_root: 0,
                id: random(),
                first_free: 0,
                schema_version: 0,
            };
            Wal::open(disk.as_mut(), None)?;
            (header, Wal::new(header.id))
        } else {
            let main = Header::decode(&page)?;
            let wal = Wal::open(disk.as_mut(), Some(main.id))?;
            if read_u32(&page, 8) != VERSION {
                // Before anything else, because an older program wouldn't
                // notice a second log.
                disk.write(FileId::Main, 0, &main.encode()[..])?;
                disk.sync(FileId::Main)?;
            }
            wal.read(disk.as_mut(), 0, wal.last_commit(), &mut page)?;
            let header = Header::decode(&page)?;
            // Until a checkpoint, the newest pages are only in the log.
            if wal.is_empty() && length < offset(header.page_count) {
                return Err(too_short());
            }
            (header, wal)
        };
        let mut pager = Pager {
            disk,
            wal,
            checkpoint_size: CHECKPOINT_SIZE,
            header,
            committed: header,
            clean: HashMap::new(),
            dirty: BTreeMap::new(),
            new,
            failed: false,
            #[cfg(test)]
            held: None,
        };
        // If this fails, because the disk is full for example, the data can
        // still be read from the log.
        if let Err(e) = pager.checkpoint(0)
            && (pager.failed || matches!(e, Error::Corrupt(_)))
        {
            return Err(e);
        }
        Ok(pager)
    }

    #[cfg(test)]
    pub fn page_count(&self) -> u32 {
        self.header.page_count
    }

    #[cfg(test)]
    pub fn first_free(&self) -> PageNo {
        self.header.first_free
    }

    #[cfg(test)]
    pub fn set_checkpoint_size(&mut self, size: u64) {
        self.checkpoint_size = size;
    }

    /// Keeps the current state readable until this is called again or the
    /// pager is dropped, or stops keeping it. Returns its commit.
    #[cfg(test)]
    pub fn hold(&mut self, hold: bool) -> u64 {
        self.held = hold.then(|| self.wal.last_commit());
        self.wal.last_commit()
    }

    /// The root page of the catalog, or 0 if the database is new.
    pub fn catalog_root(&self) -> PageNo {
        self.header.catalog_root
    }

    pub fn set_catalog_root(&mut self, root: PageNo) {
        self.header.catalog_root = root;
    }

    /// To be called with every change to a table definition.
    pub fn schema_changed(&mut self) {
        self.header.schema_version = self.header.schema_version.wrapping_add(1);
    }

    /// Fails if an earlier failure left the files in an unknown state.
    pub fn check_usable(&self) -> Result<()> {
        if self.failed {
            return Err(Error::Io(std::io::Error::other(
                "an earlier write failed, so the database must be reopened",
            )));
        }
        Ok(())
    }

    pub fn page(&mut self, no: PageNo) -> Result<&Page> {
        self.check_number(no)?;
        // Looked up twice because the borrow checker rejects returning the
        // result of the first lookup from only one branch.
        if self.dirty.contains_key(&no) {
            return Ok(&self.dirty[&no]);
        }
        let last = self.wal.last_commit();
        let key = (no, self.wal.version(no, last));
        if !self.clean.contains_key(&key) {
            let page = self.read(no, last)?;
            self.cache(key, page);
        }
        Ok(&self.clean[&key])
    }

    /// Returns a page to change. The change is written by the next commit.
    pub fn page_mut(&mut self, no: PageNo) -> Result<&mut Page> {
        self.check_number(no)?;
        if !self.dirty.contains_key(&no) {
            let last = self.wal.last_commit();
            let page = match self.clean.remove(&(no, self.wal.version(no, last))) {
                Some(page) => page,
                None => self.read(no, last)?,
            };
            self.dirty.insert(no, page);
        }
        Ok(self.dirty.get_mut(&no).expect("the page was just inserted"))
    }

    /// Finds a page to use: a free one, or else a new one at the end of the
    /// file. It is filled with zeros.
    pub fn allocate(&mut self) -> Result<PageNo> {
        let no = if self.header.first_free != 0 {
            let no = self.header.first_free;
            let page = self.page(no)?;
            if node::kind(page)? != node::Kind::Free {
                return Err(Error::corrupt("a page in use is listed as free"));
            }
            self.header.first_free = node::link(page);
            no
        } else {
            let no = self.header.page_count;
            self.header.page_count = no
                .checked_add(1)
                .ok_or_else(|| Error::Limit("the database has too many pages".into()))?;
            no
        };
        self.dirty.insert(no, Box::new([0; PAGE_SIZE]));
        Ok(no)
    }

    /// Makes a page available to [`Pager::allocate`]. Nothing may refer to it
    /// any more.
    pub fn free(&mut self, no: PageNo) -> Result<()> {
        let next = self.header.first_free;
        node::init(self.page_mut(no)?, node::Kind::Free, next);
        self.header.first_free = no;
        Ok(())
    }

    /// Makes all changes durable. If this fails, they are forgotten, as by
    /// [`Pager::rollback`], except that with [`Error::Uncertain`] they may be
    /// there after the database has been reopened.
    pub fn commit(&mut self) -> Result<()> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        let result = if self.new {
            self.create().map_err(Error::from)
        } else {
            self.append_to_log()
        };
        if let Err(e) = result {
            self.rollback();
            return Err(e);
        }
        self.committed = self.header;
        let last = self.wal.last_commit();
        for (no, page) in std::mem::take(&mut self.dirty) {
            self.cache((no, self.wal.version(no, last)), page);
        }
        // The commit is safe in the log whether or not this works. If it
        // doesn't, the next commit tries again.
        let _ = self.checkpoint(self.checkpoint_size);
        Ok(())
    }

    /// Forgets all changes since the last commit.
    pub fn rollback(&mut self) {
        self.dirty.clear();
        self.header = self.committed;
    }

    fn check_number(&self, no: PageNo) -> Result<()> {
        if no == 0 || no >= self.header.page_count {
            return Err(Error::corrupt(format!("page number {no} is invalid")));
        }
        Ok(())
    }

    /// Reads a page as it was after a commit. What the main file has must not
    /// be newer than that.
    fn read(&mut self, no: PageNo, commit: u64) -> Result<Box<Page>> {
        let mut page = Box::new([0; PAGE_SIZE]);
        if !self.wal.read(self.disk.as_mut(), no, commit, &mut page)? {
            let result = self.disk.read(FileId::Main, offset(no), &mut page[..]);
            result.map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => too_short(),
                _ => e.into(),
            })?;
        }
        check_seal(no, &page)?;
        Ok(page)
    }

    fn cache(&mut self, key: (PageNo, u64), page: Box<Page>) {
        if self.clean.len() >= CACHE_PAGES {
            // Crude, but it bounds memory, and the hot pages soon return.
            self.clean.clear();
        }
        self.clean.insert(key, page);
    }

    /// Commits by adding the changed pages to the log.
    fn append_to_log(&mut self) -> Result<()> {
        for (no, page) in &mut self.dirty {
            seal(*no, page);
        }
        let header = self.header.encode();
        let mut pages: Vec<(PageNo, &Page)> = Vec::with_capacity(self.dirty.len() + 1);
        if self.header != self.committed {
            pages.push((0, &header));
        }
        pages.extend(self.dirty.iter().map(|(no, page)| (*no, &**page)));
        self.wal.append(self.disk.as_mut(), &pages).map_err(|e| {
            self.failed = e.outcome != Outcome::Unchanged;
            match e.outcome {
                Outcome::Unknown => Error::Uncertain(e.error),
                _ => Error::Io(e.error),
            }
        })
    }

    /// Makes the first commit, which creates the database. It goes straight
    /// to the main file, which has nothing to lose yet. The header is written
    /// last, because it is what makes the file a database.
    fn create(&mut self) -> std::io::Result<()> {
        let mut write = || {
            for (no, page) in &mut self.dirty {
                seal(*no, page);
                self.disk.write(FileId::Main, offset(*no), &page[..])?;
            }
            self.disk.sync(FileId::Main)?;
            let header = self.header.encode();
            self.disk.write(FileId::Main, 0, &header[..])?;
            self.disk.sync(FileId::Main)?;
            self.disk.sync_directory()
        };
        if let Err(e) = write() {
            self.failed = true;
            let _ = self.disk.truncate(FileId::Main, 0);
            return Err(e);
        }
        self.new = false;
        Ok(())
    }

    /// The oldest commit whose state something may still read.
    fn oldest_snapshot(&self) -> u64 {
        let last = self.wal.last_commit();
        #[cfg(test)]
        let last = self.held.unwrap_or(last);
        last
    }

    /// Copies what the older log holds to the main file, if there is one, and
    /// the current log if it is longer than `limit`. Commits then go to the
    /// other log. Logs that a snapshot still needs are left for later.
    fn checkpoint(&mut self, limit: u64) -> Result<()> {
        loop {
            if self.wal.older().is_none() {
                if self.wal.length() <= limit {
                    return Ok(());
                }
                self.wal.switch();
            }
            let Some(older) = self.wal.older() else {
                return Ok(());
            };
            if self.oldest_snapshot() < older.last_commit {
                return Ok(());
            }
            self.copy_log(older)?;
        }
    }

    /// Copies the pages in the older log to the main file, then empties it.
    ///
    /// Until the main file has been synced the log keeps everything, so this
    /// can fail or be interrupted at any point and be done again.
    fn copy_log(&mut self, older: Older) -> Result<()> {
        // As of the log's last commit, even if the other log has newer pages:
        // the main file's id promises exactly this state.
        let pages = self.wal.older_pages();
        for &(no, _) in &pages {
            if no != 0 {
                let page = self.read(no, older.last_commit)?;
                self.disk.write(FileId::Main, offset(no), &page[..])?;
            }
        }
        let header = Header {
            id: older.generation,
            ..Header::decode(&*self.read(0, older.last_commit)?)?
        };
        self.disk.write(FileId::Main, 0, &header.encode()[..])?;
        self.disk.sync(FileId::Main)?;
        let result = self.wal.reset_older(self.disk.as_mut());
        if self.wal.older().is_none() {
            self.failed = result.is_err();
            // The main file's pages have changed, and are now these. What was
            // cached from it before is out of date. So far, a page's change
            // has always dropped that already, but only because nobody else
            // can commit.
            for (no, version) in pages {
                self.clean.remove(&(no, 0));
                if let Some(page) = self.clean.remove(&(no, version)) {
                    self.clean.insert((no, 0), page);
                }
            }
        }
        result.map_err(Error::from)
    }

    /// Forgets uncommitted changes, brings the main file up to date and
    /// removes the logs. If this fails, they stay, and the next open does the
    /// work instead.
    pub fn close(&mut self) -> Result<()> {
        self.rollback();
        self.check_usable()?;
        self.checkpoint(0)?;
        if self.wal.is_empty() {
            for log in LOGS {
                if self.disk.exists(log) {
                    self.disk.remove_log(log)?;
                }
            }
        }
        Ok(())
    }
}

impl Drop for Pager {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Whether page 1 is what creating a database can leave behind if it is
/// interrupted: an empty catalog, of which some disk sectors are still zeros.
/// Anything else is some other file, which must not be overwritten.
fn is_unfinished_catalog(disk: &mut dyn Disk, length: u64) -> Result<bool> {
    let mut found = vec![0; length.saturating_sub(offset(1)) as usize];
    if !found.is_empty() {
        disk.read(FileId::Main, offset(1), &mut found)?;
    }
    let mut expected = [0; PAGE_SIZE];
    node::init(&mut expected, node::Kind::Leaf, 0);
    seal(1, &mut expected);
    let sectors = found.chunks(512).zip(expected.chunks(512));
    Ok(sectors.into_iter().all(|(found, expected)| {
        expected.starts_with(found) || found.iter().all(|&byte| byte == 0)
    }))
}

fn too_short() -> Error {
    Error::corrupt("the file is shorter than it should be")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim_disk::{Fault, SimDisk};
    use crate::storage::btree;
    use crate::test_util::Random;

    fn open(disk: &SimDisk) -> Pager {
        Pager::open(Box::new(disk.clone())).unwrap()
    }

    #[test]
    fn commit_keeps_changes_and_rollback_drops_them() {
        let disk = SimDisk::new();
        let mut pager = open(&disk);
        let no = pager.allocate().unwrap();
        pager.set_catalog_root(no);
        pager.page_mut(no).unwrap()[0] = 1;
        pager.commit().unwrap();

        pager.page_mut(no).unwrap()[0] = 2;
        let extra = pager.allocate().unwrap();
        pager.rollback();
        assert_eq!(pager.page(no).unwrap()[0], 1);
        assert!(matches!(pager.page(extra), Err(Error::Corrupt(_))));

        drop(pager);
        let mut pager = open(&disk);
        assert_eq!(pager.catalog_root(), no);
        assert_eq!(pager.page(no).unwrap()[0], 1);
    }

    /// Commits random pages while holding on to random earlier states, and
    /// checks that those stay readable through switches and checkpoints.
    #[test]
    fn an_old_state_stays_readable_while_it_is_held() {
        const PAGES: u32 = 12;
        let mut both = 0;
        for seed in 0..30 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut pager = open(&disk);
            pager.set_checkpoint_size(40_000);
            for _ in 0..PAGES {
                pager.allocate().unwrap();
            }
            pager.set_catalog_root(1);
            pager.commit().unwrap();
            // What the pages have now, and what they had at the held commit.
            let mut latest = [0; PAGES as usize];
            let mut held = None;
            for round in 1..120 {
                match random.below(8) {
                    0 => held = Some((pager.hold(true), latest)),
                    1 => {
                        pager.hold(false);
                        held = None;
                    }
                    _ => {}
                }
                for _ in 0..=random.below(4) {
                    let no = random.below(PAGES.into()) as usize;
                    pager.page_mut(no as u32 + 1).unwrap()[7] = round;
                    latest[no] = round;
                }
                pager.commit().unwrap();
                both += u32::from(pager.wal.older().is_some());
                for no in 0..PAGES {
                    let index = no as usize;
                    let last = pager.wal.last_commit();
                    assert_eq!(pager.page(no + 1).unwrap()[7], latest[index], "{seed}");
                    assert_eq!(pager.read(no + 1, last).unwrap()[7], latest[index]);
                    if let Some((commit, pages)) = held {
                        let page = pager.read(no + 1, commit).unwrap();
                        assert_eq!(page[7], pages[index], "{seed}, {round}");
                    }
                }
            }
            pager.hold(false);
            pager.close().unwrap();
            assert!(!LOGS.iter().any(|&log| disk.exists(log)));
            let mut pager = open(&disk);
            for no in 0..PAGES {
                assert_eq!(pager.page(no + 1).unwrap()[7], latest[no as usize]);
            }
        }
        assert!(both > 100, "{both}");
    }

    /// Without anything to wait for, no log grows much beyond the limit.
    #[test]
    fn logs_are_used_in_turn() {
        let disk = SimDisk::new();
        let mut pager = open(&disk);
        pager.set_checkpoint_size(40_000);
        let no = pager.allocate().unwrap();
        pager.set_catalog_root(no);
        pager.commit().unwrap();
        for round in 0..200 {
            pager.page_mut(no).unwrap()[7] = round;
            pager.commit().unwrap();
            assert!(pager.wal.older().is_none());
            for log in LOGS {
                assert!(disk.content(log).len() < 100_000);
            }
        }
        assert!(LOGS.iter().all(|&log| disk.exists(log)));
    }

    #[test]
    fn any_changed_byte_is_noticed() {
        let disk = SimDisk::new();
        let mut pager = open(&disk);
        let root = btree::create(&mut pager).unwrap();
        pager.set_catalog_root(root);
        btree::insert(&mut pager, root, 1, b"value").unwrap();
        pager.commit().unwrap();
        let content = disk.content(FileId::Main);
        for (at, byte) in content.iter().enumerate() {
            disk.damage(FileId::Main, at, byte ^ 0x10);
            let result = Pager::open(Box::new(disk.clone()))
                .and_then(|mut pager| pager.page(root).map(|_| ()));
            assert!(matches!(result, Err(Error::Corrupt(_))), "byte {at}");
            disk.damage(FileId::Main, at, *byte);
        }
    }

    #[test]
    fn a_failed_append_is_harmless_but_a_failed_sync_is_not() {
        // The operations are: create the log, sync the main file, sync the
        // directory, make the log longer (which may fail), write its header,
        // sync it, write a frame, sync it.
        for (operation, usable, uncertain) in [
            (0, true, false),
            (1, false, false),
            (2, false, false),
            (4, true, false),
            (5, false, false),
            (6, true, false),
            (7, false, true),
        ] {
            let disk = SimDisk::new();
            let mut pager = open(&disk);
            let no = pager.allocate().unwrap();
            pager.set_catalog_root(no);
            pager.commit().unwrap();
            pager.page_mut(no).unwrap()[0] = 1;
            disk.set_fault(disk.operations() + operation, Fault::Error);
            match pager.commit() {
                Err(Error::Io(_)) => assert!(!uncertain, "{operation}"),
                Err(Error::Uncertain(_)) => assert!(uncertain, "{operation}"),
                other => panic!("{operation}: {other:?}"),
            }
            assert_eq!(pager.check_usable().is_ok(), usable, "{operation}");
            if usable {
                assert_eq!(pager.page(no).unwrap()[0], 0);
                pager.page_mut(no).unwrap()[0] = 2;
                pager.commit().unwrap();
                drop(pager);
                assert!(!disk.exists(FileId::Log));
                assert_eq!(open(&disk).page(no).unwrap()[0], 2);
            }
        }
    }
}
