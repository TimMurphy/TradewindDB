//! Reads and writes the pages of a database.
//!
//! Changed pages stay in memory until [`Pager::commit`] writes them to the
//! log, so [`Pager::rollback`] can undo everything since the last commit. A
//! checkpoint later copies them from the log to the main file. A page is
//! therefore looked for in memory, then in the log, then in the main file.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, Hasher, RandomState};

use super::checksum::crc32c;
use super::disk::{Disk, FileId};
use super::node;
use super::wal::{Outcome, Wal};
use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
/// Where the part of a page that its user can fill ends. A checksum follows.
pub const PAGE_END: usize = PAGE_SIZE - 4;
pub type Page = [u8; PAGE_SIZE];
pub type PageNo = u32;

const MAGIC: &[u8; 8] = b"TRADEWND";
const VERSION: u32 = 3;
/// The oldest version that can still be opened. It has zeros in place of the
/// fields that were added since.
const OLDEST_VERSION: u32 = 2;

/// How long the log can get before it is copied to the main file.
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
    /// Pages as of the last commit.
    clean: HashMap<PageNo, Box<Page>>,
    /// Pages changed since the last commit.
    dirty: BTreeMap<PageNo, Box<Page>>,
    /// Whether the database is new and nothing has been committed yet.
    new: bool,
    /// Set if the state of the files has become unknown.
    failed: bool,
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
            let id = Header::decode(&page)?.id;
            let wal = Wal::open(disk.as_mut(), Some(id))?;
            wal.read(disk.as_mut(), 0, &mut page)?;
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
        };
        // If this fails, because the disk is full for example, the data can
        // still be read from the log.
        if let Err(e) = pager.checkpoint()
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
        if !self.clean.contains_key(&no) {
            let page = self.read(no)?;
            self.cache(no, page);
        }
        Ok(&self.clean[&no])
    }

    /// Returns a page to change. The change is written by the next commit.
    pub fn page_mut(&mut self, no: PageNo) -> Result<&mut Page> {
        self.check_number(no)?;
        if !self.dirty.contains_key(&no) {
            let page = match self.clean.remove(&no) {
                Some(page) => page,
                None => self.read(no)?,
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
        for (no, page) in std::mem::take(&mut self.dirty) {
            self.cache(no, page);
        }
        if self.wal.length() > self.checkpoint_size {
            // The commit is safe in the log whether or not this works. If it
            // doesn't, the next commit tries again.
            let _ = self.checkpoint();
        }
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

    /// Reads a page as of the last commit.
    fn read(&mut self, no: PageNo) -> Result<Box<Page>> {
        let mut page = Box::new([0; PAGE_SIZE]);
        if !self.wal.read(self.disk.as_mut(), no, &mut page)? {
            let result = self.disk.read(FileId::Main, offset(no), &mut page[..]);
            result.map_err(|e| match e.kind() {
                std::io::ErrorKind::UnexpectedEof => too_short(),
                _ => e.into(),
            })?;
        }
        check_seal(no, &page)?;
        Ok(page)
    }

    fn cache(&mut self, no: PageNo, page: Box<Page>) {
        if self.clean.len() >= CACHE_PAGES {
            // Crude, but it bounds memory, and the hot pages soon return.
            self.clean.clear();
        }
        self.clean.insert(no, page);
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

    /// Copies the pages in the log to the main file, then empties the log.
    ///
    /// Until the main file has been synced the log keeps everything, so this
    /// can fail or be interrupted at any point and be done again.
    fn checkpoint(&mut self) -> Result<()> {
        if self.wal.is_empty() {
            return Ok(());
        }
        for no in self.wal.page_numbers() {
            if no != 0 {
                let page = self.read(no)?;
                self.disk.write(FileId::Main, offset(no), &page[..])?;
            }
        }
        let header = Header {
            id: self.wal.next_id(),
            ..self.committed
        };
        self.disk.write(FileId::Main, 0, &header.encode()[..])?;
        self.disk.sync(FileId::Main)?;
        let result = self.wal.reset(self.disk.as_mut());
        if self.wal.is_empty() {
            self.failed = result.is_err();
            self.header.id = header.id;
            self.committed.id = header.id;
        }
        result.map_err(Error::from)
    }

    /// Forgets uncommitted changes, brings the main file up to date and
    /// removes the log. If this fails, the log stays, and the next open does
    /// the work instead.
    pub fn close(&mut self) -> Result<()> {
        self.rollback();
        self.check_usable()?;
        if self.disk.log_exists() {
            self.checkpoint()?;
            self.disk.remove_log()?;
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
                assert!(!disk.log_exists());
                assert_eq!(open(&disk).page(no).unwrap()[0], 2);
            }
        }
    }
}
