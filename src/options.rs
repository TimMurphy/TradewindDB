//! How a database is opened.

use std::io;
use std::path::Path;

use crate::Database;
use crate::error::{Error, Result};
use crate::storage::disk::{Disk, RealDisk};
use crate::storage::fixed::FixedDisk;
use crate::storage::pager::{CACHE_PAGES, CHECKPOINT_SIZE, MEMORY, PAGE_SIZE, Pager};

/// Settings for opening a database. They are only for the [`Database`] that is opened, and
/// not saved in the file.
///
/// ```
/// use tradewinddb::Options;
///
/// # let path = std::env::temp_dir().join(format!("tradewind-doc-options-{}.tradewind", std::process::id()));
/// # let _ = std::fs::remove_file(&path);
/// let mut db = Options::new().cache_size(64 << 20).open(&path)?;
/// db.execute("CREATE TABLE ports (name TEXT NOT NULL)")?;
/// drop(db);
///
/// let mut db = Options::new().read_only(true).open(&path)?;
/// assert!(db.execute("DROP TABLE ports").is_err());
/// # drop(db);
/// # std::fs::remove_file(&path)?;
/// # Ok::<(), tradewinddb::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Options {
    cache_size: usize,
    log_size: u64,
    statement_memory: usize,
    read_only: bool,
    wait_for_disk: bool,
    threads: Option<usize>,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            cache_size: CACHE_PAGES * PAGE_SIZE,
            log_size: CHECKPOINT_SIZE,
            statement_memory: MEMORY,
            read_only: false,
            wait_for_disk: true,
            threads: None,
        }
    }
}

impl Options {
    /// The settings that [`Database::open`] uses.
    pub fn new() -> Options {
        Options::default()
    }

    /// How many bytes of the file to keep in memory, about, once they have been read. It is
    /// 16 MiB unless this is called. More is faster if the same data is read again and again.
    pub fn cache_size(mut self, bytes: usize) -> Options {
        self.cache_size = bytes;
        self
    }

    /// How many bytes of changes to collect in the log beside the database, about, before
    /// they are copied to it. It is 4 MiB unless this is called. More is faster if the same
    /// data is changed again and again, but takes more space, and the database takes longer
    /// to open after a crash. The sessions of a database share the log, and each goes by its
    /// own setting after its commits.
    pub fn log_size(mut self, bytes: u64) -> Options {
        self.log_size = bytes;
        self
    }

    /// How many bytes of memory a step of a query may use, about, before it uses a temporary
    /// file. It is 16 MiB unless this is called. Sorting, grouping, joining and removing
    /// duplicates are such steps, and a query can have several of them.
    pub fn statement_memory(mut self, bytes: usize) -> Options {
        self.statement_memory = bytes;
        self
    }

    /// How many threads a statement may use at once, at most. Unless this is called, it is
    /// the number of processor cores that the program can use. A query that reads a whole
    /// large table to group or sum up its rows divides the work among them, but never among
    /// more than 8. With 1, every statement runs in the thread that calls it.
    pub fn threads(mut self, threads: usize) -> Options {
        self.threads = Some(threads);
        self
    }

    /// Whether a commit waits until the disk has it, which it does unless this is called
    /// with `false`. Waiting is what takes most of the time of a small commit.
    ///
    /// Without it, a commit is done once the operating system has the data. If only the
    /// program crashes, nothing is lost. If the computer loses power or the operating system
    /// crashes, the last commits can be lost, and **the database can be damaged**, because
    /// nothing reaches the disk in a certain order any more. Use it for data that can be
    /// made again, such as when loading a new database or running tests. Every session of
    /// a database should have the same setting, since one that doesn't wait tells the
    /// others that its commits are safe.
    pub fn wait_for_disk(mut self, wait: bool) -> Options {
        self.wait_for_disk = wait;
        self
    }

    /// Whether statements that change something fail with [`Error::ReadOnly`]. The database
    /// has to exist then. This is also how to open one that the program can't write to.
    ///
    /// If the program can write to the database, others can change it meanwhile, and this
    /// still cleans up after one that has crashed, for example. If it can't, or the disk is
    /// full, others can only open it for reading, and this fails if anything has it open for
    /// writing. What would be in temporary files is in memory then.
    pub fn read_only(mut self, read_only: bool) -> Options {
        self.read_only = read_only;
        self
    }

    /// Opens a database file with these settings. Like [`Database::open`], this creates it
    /// if it doesn't exist, unless it is only for reading.
    pub fn open(&self, path: impl AsRef<Path>) -> Result<Database> {
        let path = path.as_ref();
        let result = RealDisk::open_or_create(path, !self.read_only);
        let result = result.and_then(|mut disk| {
            disk.set_waits(self.wait_for_disk);
            self.open_on(Box::new(disk))
        });
        match &result {
            Err(Error::Io(e))
                if self.read_only
                    && matches!(
                        e.kind(),
                        io::ErrorKind::PermissionDenied
                            | io::ErrorKind::ReadOnlyFilesystem
                            | io::ErrorKind::StorageFull
                            | io::ErrorKind::QuotaExceeded
                    ) =>
            {
                self.open_on(Box::new(FixedDisk::open(path)?))
            }
            // It may be open for reading by somebody who can't write to it.
            Err(Error::Locked) if self.read_only => match FixedDisk::open(path) {
                Ok(disk) => self.open_on(Box::new(disk)),
                Err(_) => result,
            },
            _ => result,
        }
    }

    pub(crate) fn open_on(&self, disk: Box<dyn Disk>) -> Result<Database> {
        let mut pager = Pager::open(disk)?;
        pager.set_cache_pages(self.cache_size / PAGE_SIZE);
        pager.set_checkpoint_size(self.log_size);
        pager.set_memory(self.statement_memory);
        if let Some(threads) = self.threads {
            pager.set_threads(threads);
        }
        Database::on(pager, self.read_only)
    }
}
