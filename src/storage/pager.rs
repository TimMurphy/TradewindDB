//! Reads and writes the pages of a database file.
//!
//! Changed pages stay in memory until [`Pager::commit`] writes them, so
//! [`Pager::rollback`] can undo everything since the last commit.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::RangeBounds;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

pub const PAGE_SIZE: usize = 4096;
pub type Page = [u8; PAGE_SIZE];
pub type PageNo = u32;

const MAGIC: &[u8; 8] = b"TRADEWND";
const VERSION: u32 = 1;

/// How many unchanged pages to keep in memory (4 MiB).
const CACHE_PAGES: usize = 1024;

/// The part of page 0 that changes.
///
/// Page 0 holds, in order: the magic bytes, then as `u32`s the format
/// version, the page size, the page count and the catalog's root page.
#[derive(Clone, Copy)]
struct Header {
    page_count: u32,
    /// 0 in a new database, until the catalog has been created.
    catalog_root: PageNo,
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
        page
    }

    fn decode(page: &Page, file_length: u64) -> Result<Header> {
        if page[..8] != *MAGIC {
            return Err(Error::corrupt("this is not a TradewindDB file"));
        }
        let field = |i: usize| {
            let at = 8 + i * 4;
            u32::from_le_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]])
        };
        if field(0) != VERSION {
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
        let header = Header {
            page_count: field(2),
            catalog_root: field(3),
        };
        if file_length < offset(header.page_count) {
            return Err(Error::corrupt("the file is shorter than it should be"));
        }
        if header.catalog_root == 0 || header.catalog_root >= header.page_count {
            return Err(Error::corrupt("the catalog's page number is invalid"));
        }
        Ok(header)
    }
}

fn offset(page: PageNo) -> u64 {
    u64::from(page) * PAGE_SIZE as u64
}

pub struct Pager {
    /// Locked for as long as it is open.
    file: File,
    header: Header,
    /// The header as of the last commit.
    committed: Header,
    /// Pages that match the file.
    clean: HashMap<PageNo, Box<Page>>,
    /// Pages changed since the last commit, in the order to write them.
    dirty: BTreeMap<PageNo, Box<Page>>,
    /// The path of a new database, until the first commit.
    new_path: Option<PathBuf>,
    /// Set if a commit failed, which can leave the file in an unknown state.
    failed: bool,
}

impl Pager {
    /// Opens a database file, or creates it if it is missing or empty.
    pub fn open(path: &Path) -> Result<Pager> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        file.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => Error::Locked,
            TryLockError::Error(e) => Error::Io(e),
        })?;

        let length = file.metadata()?.len();
        let header = if length == 0 {
            Header {
                page_count: 1,
                catalog_root: 0,
            }
        } else if length < PAGE_SIZE as u64 {
            return Err(Error::corrupt("this is not a TradewindDB file"));
        } else {
            let mut page = [0; PAGE_SIZE];
            file.read_exact(&mut page)?;
            Header::decode(&page, length)?
        };
        Ok(Pager {
            file,
            header,
            committed: header,
            clean: HashMap::new(),
            dirty: BTreeMap::new(),
            new_path: (length == 0).then(|| path.to_path_buf()),
            failed: false,
        })
    }

    /// The root page of the catalog, or 0 if the database is new.
    pub fn catalog_root(&self) -> PageNo {
        self.header.catalog_root
    }

    pub fn set_catalog_root(&mut self, root: PageNo) {
        self.header.catalog_root = root;
    }

    /// Fails if an earlier commit did.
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

    /// Adds a page of zeros to the database.
    pub fn allocate(&mut self) -> Result<PageNo> {
        let no = self.header.page_count;
        self.header.page_count = no
            .checked_add(1)
            .ok_or_else(|| Error::Limit("the database has too many pages".into()))?;
        self.dirty.insert(no, Box::new([0; PAGE_SIZE]));
        Ok(no)
    }

    /// Writes all changes and waits until they are on disk.
    pub fn commit(&mut self) -> Result<()> {
        if self.dirty.is_empty() {
            return Ok(());
        }
        if let Err(e) = self.write_changes() {
            self.failed = true;
            return Err(e.into());
        }
        self.committed = self.header;
        self.new_path = None;
        for (no, page) in std::mem::take(&mut self.dirty) {
            self.cache(no, page);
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

    fn read(&mut self, no: PageNo) -> Result<Box<Page>> {
        let mut page = Box::new([0; PAGE_SIZE]);
        self.file.seek(SeekFrom::Start(offset(no)))?;
        self.file.read_exact(&mut page[..])?;
        Ok(page)
    }

    fn cache(&mut self, no: PageNo, page: Box<Page>) {
        if self.clean.len() >= CACHE_PAGES {
            // Crude, but it bounds memory, and the hot pages soon return.
            self.clean.clear();
        }
        self.clean.insert(no, page);
    }

    fn write_changes(&mut self) -> std::io::Result<()> {
        // Growing the file is what fails when the disk is full, so finish
        // that before touching any page that is in use. The sync is needed
        // because some file systems only then report that there is no space.
        let first_new = self.committed.page_count;
        if self.header.page_count > first_new
            && let Err(e) = self
                .write_pages(first_new..)
                .and_then(|()| self.file.sync_all())
        {
            // The committed pages are intact. Giving back the space is only
            // tidying up, except that a new database has to be left empty.
            let length = match self.new_path {
                Some(_) => 0,
                None => offset(first_new),
            };
            let _ = self.file.set_len(length);
            return Err(e);
        }

        self.write_pages(..first_new)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(&self.header.encode()[..])?;
        self.file.sync_all()?;
        match &self.new_path {
            Some(path) => sync_directory_of(path),
            None => Ok(()),
        }
    }

    fn write_pages(&mut self, range: impl RangeBounds<PageNo>) -> std::io::Result<()> {
        for (no, page) in self.dirty.range(range) {
            self.file.seek(SeekFrom::Start(offset(*no)))?;
            self.file.write_all(&page[..])?;
        }
        Ok(())
    }
}

/// Makes a new file's directory entry durable. Syncing the file doesn't.
#[cfg(unix)]
fn sync_directory_of(path: &Path) -> std::io::Result<()> {
    use std::io::ErrorKind;

    // Resolving the path first finds the right directory for a symbolic link.
    let path = path.canonicalize()?;
    let Some(directory) = path.parent() else {
        return Ok(());
    };
    match File::open(directory)?.sync_all() {
        // Some file systems have no such operation.
        Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => Ok(()),
        result => result,
    }
}

/// Only Unix lets a program sync a directory.
#[cfg(not(unix))]
fn sync_directory_of(_: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TempFile;

    #[test]
    fn commit_keeps_changes_and_rollback_drops_them() {
        let file = TempFile::new();
        let mut pager = Pager::open(file.path()).unwrap();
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
        let mut pager = Pager::open(file.path()).unwrap();
        assert_eq!(pager.catalog_root(), no);
        assert_eq!(pager.page(no).unwrap()[0], 1);
    }

    #[test]
    fn a_failed_commit_makes_the_pager_unusable() {
        let file = TempFile::new();
        let mut pager = Pager::open(file.path()).unwrap();
        pager.allocate().unwrap();
        pager.file = File::open(file.path()).unwrap(); // read-only
        assert!(matches!(pager.commit(), Err(Error::Io(_))));
        assert!(matches!(pager.check_usable(), Err(Error::Io(_))));
    }
}
