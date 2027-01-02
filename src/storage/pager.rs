//! Reads and writes the pages of a database.
//!
//! Changed pages stay in memory until [`Pager::commit`] writes them to the
//! log and has that synced, so [`Pager::rollback`] can undo everything since the last commit. A
//! checkpoint later copies them from the log to the main file. A page is
//! therefore looked for in memory, then in the log, then in the main file.
//!
//! There are two logs, used in turn. Once one is long enough, commits go to
//! the other, and the first is copied. That has to wait for snapshots from
//! before the switch, which may need what the main file has now.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::hash::{BuildHasher, BuildHasherDefault, Hasher, RandomState};
use std::io::Write;
use std::ops::RangeInclusive;
use std::sync::Arc;
use std::time::Duration;

use super::cache::{Cache, PageHasher};
use super::checksum::{self, Zeros, crc32c};
use super::claims::{Claims, Kind};
use super::delta;
use super::disk::{Disk, FileId, LOGS, Lock, LockKind};
use super::node::{self, Key};
use super::state::{LogState, LogStatus, State};
use super::temporary::{self, Block, Temporary};
use super::wal::{AppendError, Fresh, MainFile, Outcome, Place, Version, Wal, Written, damaged};
use crate::error::{Error, Result};
use crate::interrupt::Interrupter;

pub const PAGE_SIZE: usize = 4096;
/// Where the part of a page that its user can fill ends. A checksum follows.
pub const PAGE_END: usize = PAGE_SIZE - 4;
pub type Page = [u8; PAGE_SIZE];
pub type PageNo = u32;

pub const MAGIC: &[u8; 8] = b"TRADEWND";
/// The version of the file format.
const VERSION: u32 = 1;

/// How much memory each step of a query can use before it uses a file.
pub const MEMORY: usize = 16 << 20;

/// How long a log can get before commits go to the other one.
pub const CHECKPOINT_SIZE: u64 = 4 * 1024 * 1024;

/// How many unchanged pages to keep in memory (16 MiB).
pub const CACHE_PAGES: usize = 4096;

/// How many pages a statement may look at while it keeps others from committing, as
/// [`Pager::begin_alone`] says. Changing a row of a table with a few indexes takes about 30.
const ALONE_PAGES: u32 = 128;

/// The fewest pages that a log may have only changes to, however small it is.
const ONLY_CHANGES: usize = 4;
/// How many times the size of a log the pages may have that it only has changes to.
const ONLY_CHANGES_LOGS: usize = 4;

/// Of how many changed pages a commit keeps what they had before, so that it can write
/// only what it changed in them. They take as much memory again as the changed pages.
const BASES: usize = 4096;

/// How many pages a checkpoint writes to the main file at once, at most. The tests count
/// the operations of the disk, which must not depend on which pages follow each other.
const COPIED_AT_ONCE: usize = if cfg!(test) { 1 } else { 64 };
/// How many pages a new log is started with at once.
const CARRIED_AT_ONCE: usize = if cfg!(test) { 2 } else { 64 };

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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Header {
    pub page_count: u32,
    /// 0 in a new database, until the catalog has been created.
    pub catalog_root: PageNo,
    /// Tells apart databases, and versions of one database's main file. It is
    /// random, and every checkpoint changes it.
    pub id: u64,
    /// The first in the list of unused pages, or 0 if there are none.
    pub first_free: PageNo,
    /// Changes whenever a table definition does. It wraps around.
    pub schema_version: u32,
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

/// Like [`seal`], and returns what [`checksum::raw`] does for the whole page, so that a
/// log doesn't have to go through it again for a checksum of its own.
fn seal_once(no: PageNo, page: &mut Page) -> u32 {
    static CONTENT: Zeros = Zeros::new(PAGE_END);
    if no == 0 {
        seal(no, page);
        return checksum::raw(&page[..]);
    }
    let content = checksum::raw(&page[..PAGE_END]);
    let sum = checksum::joined(&[&no.to_le_bytes()], content, &CONTENT).to_le_bytes();
    page[PAGE_END..].copy_from_slice(&sum);
    checksum::add(content, &sum)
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

/// One session's view of a database.
///
/// Sessions coordinate through the locks and the state in the lock folder.
/// They take locks in this order: [`Lock::Gate`], [`Lock::Checkpoint`],
/// [`Lock::Sync`], [`Lock::Commit`], [`Lock::Claims`]. Nobody waits for any other lock while
/// holding these, so they can't wait for each other. Waiting for a row isn't
/// waiting for a lock, and is done without any of them.
pub struct Pager {
    disk: Box<dyn Disk>,
    wal: Wal,
    checkpoint_size: u64,
    /// The commit whose state is being read.
    view: u64,
    /// The header in that state, with any changes since.
    header: Header,
    /// Unchanged pages.
    clean: Cache,
    /// Pages changed since the last commit.
    dirty: BTreeMap<PageNo, Arc<Page>>,
    /// What some of the pages in `dirty` had before they were changed, with the commits
    /// that wrote that.
    bases: HashMap<PageNo, (u64, Arc<Page>), BuildHasherDefault<PageHasher>>,
    /// How many `bases` there can be.
    bases_limit: usize,
    /// The cells that were taken out of some of the pages in `bases`, if nothing else has
    /// changed in them: for each its place among the slots at the time, and its size.
    removals: HashMap<PageNo, Vec<(u16, u16)>, BuildHasherDefault<PageHasher>>,
    /// Whether the database is new and nothing has been committed yet.
    new: bool,
    /// Set if the state of the files has become unknown.
    failed: bool,
    /// Whether this holds [`Lock::Gate`].
    gate: bool,
    /// Whether this holds [`Lock::Sync`].
    syncing: bool,
    /// Whether this holds [`Lock::Commit`].
    writing: bool,
    /// When this got that lock.
    writing_since: Duration,
    /// For how long the last commit had it.
    commit_time: Duration,
    snapshot: Option<Snapshot>,
    /// Whether the statement holds [`Lock::Commit`] from its start, as
    /// [`Pager::begin_alone`] says.
    alone: bool,
    /// How many pages it has looked at.
    alone_pages: u32,
    /// How many it may look at.
    alone_limit: u32,
    claims: Claims,
    /// Data of the current statement that doesn't fit in memory.
    temporary: Option<Temporary>,
    /// How many pages the compact copy has so far that is being made.
    copied: PageNo,
    /// How much memory a step of a query may use before it uses a file.
    memory: usize,
    /// How many threads a statement may use at once.
    threads: usize,
    /// When to give up waiting for a row.
    deadline: Option<Duration>,
    interrupter: Interrupter,
    /// Whether there is nothing to do any more when this is dropped.
    closed: bool,
}

/// What a transaction sees.
struct Snapshot {
    /// Which of [`Lock::Snapshots`] this holds.
    log: usize,
    commit: u64,
    header: Header,
}

impl Pager {
    /// Opens a database, or creates it if its file is empty. If the last user
    /// didn't close it properly, this recovers what was committed.
    ///
    /// Others can't open a new database until the first commit has created it.
    pub fn open(mut disk: Box<dyn Disk>) -> Result<Pager> {
        loop {
            disk.open_folder()?;
            disk.lock(Lock::Gate, LockKind::Exclusive)?;
            if disk.folder_is_current()? {
                // Compacting can have replaced the file while this waited.
                disk.open_main()?;
                break;
            }
            // The last session to close removed it while this one waited.
        }
        let mut pager = Pager {
            disk,
            wal: Wal::new(),
            checkpoint_size: CHECKPOINT_SIZE,
            view: 0,
            header: Header::default(),
            clean: Cache::new(CACHE_PAGES),
            dirty: BTreeMap::new(),
            bases: HashMap::default(),
            bases_limit: BASES,
            removals: HashMap::default(),
            new: false,
            failed: false,
            gate: true,
            syncing: false,
            writing: false,
            writing_since: Duration::ZERO,
            commit_time: Duration::ZERO,
            snapshot: None,
            alone: false,
            alone_pages: 0,
            alone_limit: ALONE_PAGES,
            claims: Claims::default(),
            temporary: None,
            copied: 0,
            memory: MEMORY,
            threads: std::thread::available_parallelism().map_or(1, usize::from),
            deadline: None,
            interrupter: Interrupter::default(),
            // Until the database has been recovered, or somebody else turns
            // out to have it open, the state file can't be trusted. Closing
            // the database would rely on it, and could lose commits.
            closed: true,
        };
        if pager.disk.try_lock(Lock::Open, LockKind::Exclusive)? {
            // Somebody who can't write to it may have it open, and then keeps the main file
            // locked. Or they may be finding out just now whether anybody has it open, which
            // takes no time.
            let mut locked = pager.disk.try_lock(Lock::Main, LockKind::Exclusive);
            for _ in 0..10 {
                if !matches!(locked, Ok(false)) {
                    break;
                }
                pager.disk.sleep(Duration::from_millis(5));
                locked = pager.disk.try_lock(Lock::Main, LockKind::Exclusive);
            }
            let result = match locked {
                Ok(true) => pager.recover(),
                Ok(false) => Err(Error::Locked),
                Err(e) => Err(e.into()),
            };
            pager.disk.unlock(Lock::Main);
            if let Err(e) = result {
                pager.disk.remove_folder();
                return Err(e);
            }
            pager.closed = false;
            // If somebody was killed while making it.
            pager.disk.remove_compact();
            // If this fails, because there is no space for the main file to
            // grow for example, the data can still be read from the logs.
            if let Err(e) = pager.checkpoint(0)
                && (pager.failed || matches!(e, Error::Corrupt(_)))
            {
                return Err(e);
            }
            pager.disk.unlock(Lock::Open);
        } else if !State::is_shared_by_this_version(pager.disk.as_mut())? {
            // Nothing in the folder may be touched, not even to close it.
            return Err(Error::Locked);
        }
        // Nobody can take it exclusively now, because that needs the gate.
        pager.disk.lock(Lock::Open, LockKind::Shared)?;
        pager.closed = false;
        temporary::remove_abandoned(pager.disk.as_mut());
        if !pager.new {
            pager.open_gate();
            pager.begin()?;
            pager.end();
        }
        Ok(pager)
    }

    /// Finds out what the files have. For the first session to open them.
    fn recover(&mut self) -> Result<()> {
        let disk = self.disk.as_mut();
        let length = disk.length(FileId::Main)?;
        let mut page = [0; PAGE_SIZE];
        let start = length.min(PAGE_SIZE as u64) as usize;
        disk.read(FileId::Main, 0, &mut page[..start])?;
        // Creating a database writes the header last. Without one, the file
        // is empty or its creation was interrupted. By then it has two pages
        // at most, so anything longer is a damaged database instead.
        self.new =
            length <= offset(2) && page == [0; PAGE_SIZE] && is_unfinished_catalog(disk, length)?;
        if self.new {
            self.wal = Wal::recover(disk, None)?;
            self.header = Header {
                page_count: 1,
                id: random(),
                ..Header::default()
            };
        } else {
            let main = Header::decode(&page)?;
            self.wal = Wal::recover(disk, Some(main.id))?;
            let last = self.wal.last_commit();
            if let Place::Gone(log) = self.wal.read(disk, 0, last, &mut page)? {
                return Err(damaged(disk, LOGS[log]));
            }
            self.header = Header {
                id: main.id,
                ..Header::decode(&page)?
            };
            // Until a checkpoint, the newest pages are only in the log.
            if self.wal.is_empty() && length < offset(self.header.page_count) {
                return Err(too_short());
            }
        }
        self.wal.publish_first(disk, self.header)?;
        Ok(())
    }

    /// Lets others open and close the database.
    fn open_gate(&mut self) {
        if std::mem::take(&mut self.gate) {
            self.disk.unlock(Lock::Gate);
        }
    }

    /// Takes a snapshot: until [`Pager::end`], or a commit, this reads the
    /// database as it is now, whatever others commit.
    pub fn begin(&mut self) -> Result<()> {
        if self.closed {
            // The lock folder can be somebody else's by now.
            self.check_usable()?;
        }
        if self.new {
            return Ok(());
        }
        loop {
            // A log can only be copied once no snapshot is left from while
            // commits went to it. So the lock has to be for the log that is
            // current at a moment when the lock is already held.
            let current = self.read_state()?.current;
            self.disk.lock(Lock::Snapshots(current), LockKind::Shared)?;
            self.snapshot = Some(Snapshot {
                log: current,
                commit: 0,
                header: Header::default(),
            });
            let result = self
                .read_state()
                .and_then(|state| Ok(state.current == current && self.refresh(state)?));
            match result {
                Ok(true) => {
                    self.show_synced();
                    self.snapshot = Some(Snapshot {
                        log: current,
                        commit: self.view,
                        header: self.header,
                    });
                    return Ok(());
                }
                Ok(false) => self.end_snapshot(),
                Err(e) => {
                    self.end_snapshot();
                    return Err(e);
                }
            }
        }
    }

    /// Takes a snapshot for a statement that is a transaction of its own and changes
    /// rows. Nobody else can commit until it ends, so it sees the newest version of
    /// everything, has no conflicts, and needn't tell others which rows it changes. It
    /// only has to find out that no open transaction has them, when it commits.
    ///
    /// This is for statements that change little. One that looks at more than
    /// [`ALONE_PAGES`] pages fails with [`Error::Conflict`], as does one whose rows
    /// somebody else has. Both have to be run again after [`Pager::begin`].
    pub fn begin_alone(&mut self) -> Result<()> {
        if self.closed {
            self.check_usable()?;
        }
        if self.new {
            return Ok(());
        }
        self.start_writing()?;
        // While this has the lock for commits, no other log becomes the current one.
        let current = self.wal.state().current;
        if let Err(e) = self.disk.lock(Lock::Snapshots(current), LockKind::Shared) {
            self.stop_writing();
            return Err(e.into());
        }
        self.show_written();
        self.snapshot = Some(Snapshot {
            log: current,
            commit: self.view,
            header: self.header,
        });
        self.alone = true;
        self.alone_pages = 0;
        self.claims.set_alone(true);
        Ok(())
    }

    /// Sets how many pages a statement may look at after [`Pager::begin_alone`].
    #[cfg(test)]
    pub fn set_alone_limit(&mut self, pages: u32) {
        self.alone_limit = pages;
    }

    /// Makes every commit write the pages that it changes as a whole.
    #[cfg(test)]
    pub fn write_whole_pages(&mut self) {
        self.bases_limit = 0;
    }

    /// Whether no open transaction has claimed anything that the statement has, after
    /// [`Pager::begin_alone`]. If one has, what the statement found may be about to
    /// change, and it has to wait for that like any other.
    pub fn claims_are_free(&mut self) -> Result<bool> {
        self.disk.lock(Lock::Claims, LockKind::Exclusive)?;
        let result = self.claims.are_free(self.disk.as_mut());
        self.disk.unlock(Lock::Claims);
        Ok(result?)
    }

    /// Whether the statement began with [`Pager::begin_alone`] and sees a commit that
    /// hasn't been synced. What it changes is synced together with that commit. But
    /// if it changes nothing, its result is of something that can still be lost.
    pub fn sees_unsynced(&self) -> bool {
        let state = self.wal.state();
        self.alone && state.synced < state.last_commit
    }

    /// Whether the statement began with [`Pager::begin_alone`] and hasn't ended.
    pub fn is_alone(&self) -> bool {
        self.alone
    }

    /// Gives up the snapshot, if there is one, and all claims to rows.
    pub fn end(&mut self) {
        if self.alone {
            self.stop_writing();
        }
        // First, because the session can lose its number along with the claims.
        self.remove_temporary();
        self.end_snapshot();
        self.claims.release(self.disk.as_mut());
    }

    /// Gives up the snapshot, but keeps the claims. Nobody else can change
    /// those rows, so the next snapshot has their newest version.
    pub fn end_snapshot(&mut self) {
        if let Some(snapshot) = self.snapshot.take() {
            self.disk.unlock(Lock::Snapshots(snapshot.log));
        }
    }

    /// How much memory a step of a query may use, about, before it puts rows
    /// into blocks.
    pub fn memory(&self) -> usize {
        self.memory
    }

    pub fn set_memory(&mut self, memory: usize) {
        self.memory = memory;
    }

    /// How many threads a statement may use at once.
    pub fn threads(&self) -> usize {
        self.threads
    }

    pub fn set_threads(&mut self, threads: usize) {
        self.threads = threads.max(1);
    }

    /// How much fits in a block of the temporary file.
    pub fn block_size(&self) -> usize {
        (self.memory / 256).clamp(64, 1 << 16)
    }

    /// Writes a block to the temporary file, and starts that if necessary.
    pub fn write_block(&mut self, bytes: &[u8]) -> Result<Block> {
        self.interrupter.check()?;
        let block_size = self.block_size();
        let disk = self.disk.as_mut();
        if self.temporary.is_none() {
            self.temporary = Some(Temporary::new(disk, &mut self.claims, block_size)?);
        }
        let file = self.temporary.as_mut();
        file.expect("it has just been started").write(disk, bytes)
    }

    /// Adds what is in a block to `bytes`, and frees the block.
    pub fn read_block(&mut self, block: Block, bytes: &mut Vec<u8>) -> Result<()> {
        self.interrupter.check()?;
        let file = self.temporary.as_mut();
        let file = file.ok_or_else(|| Error::corrupt("a temporary file has gone missing"))?;
        file.read(self.disk.as_mut(), block, bytes)
    }

    /// Removes the temporary file, if there is one. To be called at the end of
    /// each statement that could have used it.
    pub fn remove_temporary(&mut self) {
        if let Some(file) = self.temporary.take() {
            file.remove(self.disk.as_mut());
        }
    }

    /// Sets how long [`Pager::claim`] may wait, in total, from now on.
    pub fn set_wait(&mut self, limit: Option<Duration>) {
        let now = self.disk.now();
        self.deadline = limit.and_then(|limit| now.checked_add(limit));
    }

    /// What stops the statement. Reading and changing pages checks it, so others
    /// only have to do so where they work for long without that. Once the log is
    /// written at a commit, nothing does any more.
    pub fn interrupter(&self) -> &Interrupter {
        &self.interrupter
    }

    /// Lets something else stop statements, and returns what did so before.
    pub fn set_interrupter(&mut self, interrupter: Interrupter) -> Interrupter {
        std::mem::replace(&mut self.interrupter, interrupter)
    }

    /// Whether the time set by [`Pager::set_wait`] is over.
    pub fn waited_too_long(&mut self) -> bool {
        let now = self.disk.now();
        self.deadline.is_some_and(|deadline| now >= deadline)
    }

    pub fn has_claims(&self) -> bool {
        self.claims.any()
    }

    /// Takes numbers for rows of a table, as [`Claims::take_numbers`] says.
    pub fn take_numbers(
        &mut self,
        table: u32,
        least: i64,
        count: i64,
    ) -> Result<Option<RangeInclusive<i64>>> {
        let (least, count) = (least.max(0).cast_unsigned(), count.cast_unsigned());
        let taken = self
            .claims
            .take_numbers(self.disk.as_mut(), table, least, count)?;
        Ok(taken.map(|taken| taken.start().cast_signed()..=taken.end().cast_signed()))
    }

    /// Keeps other transactions from changing rows of the table with this
    /// number, until [`Pager::end`]. Waits while any of them have changed one.
    /// Returns the keys that weren't claimed already. These may have been
    /// changed since the snapshot, which the caller has to check.
    pub fn claim(&mut self, table: u32, keys: &[u64]) -> Result<Vec<u64>> {
        self.claim_as(table, Kind::Rows, keys)
    }

    /// The same for what `kind` says.
    pub fn claim_as(&mut self, table: u32, kind: Kind, keys: &[u64]) -> Result<Vec<u64>> {
        self.claims.claim(
            self.disk.as_mut(),
            table,
            kind,
            keys,
            self.deadline,
            &self.interrupter,
        )
    }

    /// Whether anything was committed since the snapshot, as far as this knows
    /// already. After [`Pager::start_writing`], that is everything.
    pub fn is_outdated(&self) -> bool {
        let snapshot = self.snapshot.as_ref();
        snapshot.is_some_and(|snapshot| snapshot.commit != self.wal.last_commit())
    }

    /// Finds out whether anything was committed since the snapshot. If so,
    /// [`Pager::show_written`] and [`Pager::show_snapshot`] then choose which
    /// of the two to read.
    ///
    /// This includes commits that haven't been synced. A session that waits
    /// for that still has its claims, but not if it was killed.
    pub fn look_for_changes(&mut self) -> Result<bool> {
        let Some(commit) = self.snapshot.as_ref().map(|snapshot| snapshot.commit) else {
            return Ok(false);
        };
        if self.alone {
            return Ok(false);
        }
        loop {
            let state = self.read_state()?;
            // The snapshot's lock protects the newest state too: the log that
            // has it can't be copied before the one that the lock is for.
            if self.refresh(state)? {
                return Ok(self.wal.last_commit() != commit);
            }
        }
    }

    /// Reads what the last commit left, even if that hasn't been synced. To
    /// change it, or to find out whether a row has been changed.
    pub fn show_written(&mut self) {
        let state = self.wal.state();
        self.view = state.last_commit;
        if self.dirty.is_empty() {
            self.header = state.header;
        }
    }

    /// Reads the newest version that can't be lost any more.
    fn show_synced(&mut self) {
        let state = self.wal.state();
        self.view = state.synced;
        if self.dirty.is_empty() {
            self.header = state.synced_header;
        }
    }

    pub fn show_snapshot(&mut self) {
        if let Some(snapshot) = &self.snapshot {
            self.view = snapshot.commit;
            self.header = snapshot.header;
        }
    }

    /// Reads the newest state, with or without the lock for commits.
    fn read_state(&mut self) -> Result<State> {
        if self.writing {
            let state = State::read(self.disk.as_mut())?;
            return state.ok_or_else(|| self.state_missing());
        }
        // It may just be changing, which takes no time, unless the system lets that session
        // wait in the middle of it. Waiting for the lock could take as long as a commit.
        for attempt in 0..20 {
            if let Some(state) = State::read_unlocked(self.disk.as_mut())? {
                return Ok(state);
            }
            if attempt > 2 {
                self.disk.sleep(Duration::from_millis(1));
            }
        }
        // Whoever was changing it may have been killed. With the lock, the slot that is
        // complete is certain to have the newest state.
        self.disk.lock(Lock::Commit, LockKind::Exclusive)?;
        let state = State::read(self.disk.as_mut());
        self.disk.unlock(Lock::Commit);
        state?.ok_or_else(|| self.state_missing())
    }

    fn state_missing(&self) -> Error {
        Error::corrupt(format!(
            "the files in {} are damaged; close the database everywhere, then open it again",
            self.disk.name(FileId::State)
        ))
    }

    /// Catches up with other sessions. Returns whether the state was still up
    /// to date. What is being read stays the same.
    fn refresh(&mut self, state: State) -> Result<bool> {
        if state.failed {
            self.failed = true;
            self.check_usable()?;
        }
        let before = self.wal.last_commit();
        let refreshed = self.wal.refresh(self.disk.as_mut(), state);
        let fresh = self.wal.take_fresh();
        let Some(main_file) = refreshed? else {
            let now = self.read_state()?;
            let same = (0..2).all(|i| {
                let (now, then) = (now.logs[i], state.logs[i]);
                (now.status, now.generation) == (then.status, then.generation)
            });
            if same {
                return Err(Error::corrupt("a log is damaged"));
            }
            return Ok(false);
        };
        match main_file {
            MainFile::Unchanged => {}
            MainFile::Has(pages) => {
                for (no, version) in pages {
                    self.clean.remove(&(no, 0));
                    if let Some(page) = self.clean.remove(&(no, version)) {
                        self.clean.insert((no, 0), page);
                    }
                }
            }
            MainFile::Changed => self.clean.forget_main(),
        }
        // Whoever reads what has been synced, or has a snapshot, may need the older version.
        let newest_read = match &self.snapshot {
            // One that is just being taken has no commit yet.
            Some(snapshot) if snapshot.commit > 0 => snapshot.commit.min(state.synced),
            _ => state.synced,
        };
        for (no, commit, fresh) in fresh {
            let page = match fresh {
                Fresh::Page(page) => Some(page),
                Fresh::Changes { base, changes } => {
                    let page = match commit > newest_read {
                        true => self.clean.use_page(&(no, base)).cloned(),
                        false => self.clean.remove(&(no, base)),
                    };
                    // If the changes aren't valid, whoever reads the page finds out.
                    page.filter(|_| no != 0).and_then(|mut page| {
                        delta::apply(Arc::make_mut(&mut page), &changes)?;
                        Some(page)
                    })
                }
            };
            if let Some(page) = page {
                self.clean.insert((no, commit), page);
            }
        }
        debug_assert!(
            self.dirty.is_empty() || before == state.last_commit,
            "changes to an old version"
        );
        Ok(true)
    }

    /// Keeps others from committing, and moves on to the newest version of the
    /// database, for the changes to be made there. [`Pager::commit`] and
    /// [`Pager::rollback`] end this.
    pub fn start_writing(&mut self) -> Result<()> {
        if self.writing || self.new {
            return Ok(());
        }
        if !self.try_start_writing()? {
            // Another session was killed. Cleaning up needs the other lock too.
            self.with_sync_lock(|pager| pager.try_start_writing().map(|_| ()))?;
        }
        Ok(())
    }

    /// Returns whether it could be done without [`Lock::Sync`].
    fn try_start_writing(&mut self) -> Result<bool> {
        self.disk.lock(Lock::Commit, LockKind::Exclusive)?;
        self.writing = true;
        self.writing_since = self.disk.now();
        let result = self.catch_up();
        if !matches!(result, Ok(true)) {
            self.stop_writing();
        }
        result
    }

    /// The number of the last commit that this session sees now. While it is the same,
    /// the database is too.
    pub fn view(&self) -> u64 {
        self.view
    }

    /// Does nothing for a while, so that others get their turn.
    pub fn pause(&mut self, time: Duration) {
        self.disk.sleep(time);
    }

    fn stop_writing(&mut self) {
        if std::mem::take(&mut self.alone) {
            self.claims.set_alone(false);
        }
        if std::mem::take(&mut self.writing) {
            self.disk.unlock(Lock::Commit);
        }
    }

    /// For how long the last commit kept others from making theirs.
    pub fn commit_time(&self) -> Duration {
        self.commit_time
    }

    /// Does something while nobody else syncs commits.
    fn with_sync_lock<T>(&mut self, action: impl FnOnce(&mut Pager) -> Result<T>) -> Result<T> {
        debug_assert!(!self.syncing && !self.writing);
        self.disk.lock(Lock::Sync, LockKind::Exclusive)?;
        self.syncing = true;
        let result = action(self);
        self.syncing = false;
        self.disk.unlock(Lock::Sync);
        result
    }

    /// Moves on to the newest version of the database, and cleans up after a
    /// session that failed or was killed while it held the lock for commits.
    /// Returns `false` if that is necessary, but needs [`Lock::Sync`].
    fn catch_up(&mut self) -> Result<bool> {
        let state = State::read(self.disk.as_mut())?.ok_or_else(|| self.state_missing())?;
        if state.failed {
            self.failed = true;
            self.check_usable()?;
        }
        if !self.refresh(state)? {
            return Err(Error::corrupt("a log is damaged"));
        }
        if state.busy {
            if !self.syncing {
                return Ok(false);
            }
            let result = self.wal.clean_up(self.disk.as_mut());
            result.map_err(|e| self.append_failed(e))?;
        }
        self.show_written();
        Ok(true)
    }

    /// Waits until everything up to this commit is on the disk. Whoever gets
    /// the lock first syncs all that has been written by then, so most of those
    /// who wait for it have nothing left to do.
    fn sync_up_to(&mut self, commit: u64) -> Result<()> {
        self.with_sync_lock(|pager| {
            let mut state = pager.read_state()?;
            if state.synced < commit {
                return pager.sync_log(commit);
            }
            // The commit is safe, even if this finds that something is wrong.
            // Whatever that is, it also gets in the way of the next snapshot.
            while let Ok(false) = pager.refresh(state) {
                state = pager.read_state()?;
            }
            Ok(())
        })
    }

    /// Syncs the current log. Others can commit during that. Needs
    /// [`Lock::Sync`].
    fn sync_log(&mut self, commit: u64) -> Result<()> {
        self.start_writing()?;
        if self.wal.state().synced >= commit {
            // Cleaning up has done it.
            self.stop_writing();
            return Ok(());
        }
        let started = self.wal.start_sync(self.disk.as_mut());
        let started = started.map_err(|e| self.append_failed(e));
        let target = *self.wal.state();
        self.stop_writing();
        started?;

        let synced = self.disk.sync(LOGS[target.current]);
        self.disk.lock(Lock::Commit, LockKind::Exclusive)?;
        self.writing = true;
        let result = self.finish_sync(target, synced);
        self.stop_writing();
        result
    }

    /// Tells every session how the sync of what was there at `target` went.
    /// Nobody else can have switched logs since.
    fn finish_sync(&mut self, target: State, synced: std::io::Result<()>) -> Result<()> {
        // Others have committed since. This session then learns of that and of
        // the sync like any other.
        let state = State::read(self.disk.as_mut())?;
        let mut state = state.ok_or_else(|| self.state_missing())?;
        state.sequence += 1;
        if synced.is_ok() {
            state.syncing = false;
            state.synced = target.last_commit;
            state.synced_header = Header {
                id: state.header.id,
                ..target.header
            };
            state.synced_length = target.logs[target.current].length;
        } else {
            self.failed = true;
            state.failed = true;
        }
        // If this fails, the next to sync finds that this one didn't finish.
        let written = state.write(self.disk.as_mut());
        synced?;
        written?;
        let _ = self.refresh(state);
        Ok(())
    }

    /// Waits until what [`Pager::look_for_changes`] found is on the disk, so
    /// that the next snapshot has it. It may be from a session that was killed
    /// before it could do that.
    pub fn settle(&mut self) -> Result<()> {
        if self.alone {
            // Its snapshot is the newest version, and it can't sync with the lock for
            // commits. The statement is run again without it.
            return Ok(());
        }
        let state = self.wal.state();
        let (written, synced) = (state.last_commit, state.synced);
        if synced < written {
            let result = self.sync_up_to(written);
            self.show_snapshot();
            result?;
        }
        Ok(())
    }

    /// Takes note of a failure to write to a log. Needs the lock for commits.
    fn append_failed(&mut self, e: AppendError) -> Error {
        if e.outcome != Outcome::Unchanged {
            self.failed = true;
            // Others must not build on this either. If they can't be told,
            // they find the log busy, and clean up.
            let _ = self
                .wal
                .publish(self.disk.as_mut(), |state| state.failed = true);
        }
        match e.outcome {
            Outcome::Unknown => Error::Uncertain(e.error),
            _ => Error::Io(e.error),
        }
    }

    pub fn page_count(&self) -> u32 {
        self.header.page_count
    }

    /// The first in the list of unused pages, or 0 if there are none.
    pub fn first_free(&self) -> PageNo {
        self.header.first_free
    }

    /// How many pages have been changed since the last commit.
    #[cfg(test)]
    pub fn changed_pages(&self) -> usize {
        self.dirty.len()
    }

    pub fn set_cache_pages(&mut self, count: usize) {
        self.clean.set_pages(count);
    }

    pub fn set_checkpoint_size(&mut self, size: u64) {
        self.checkpoint_size = size;
    }

    /// Changes whenever a table definition does.
    pub fn schema_version(&self) -> u32 {
        self.header.schema_version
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

    /// Makes this read all pages from the disk again.
    pub fn forget_cache(&mut self) {
        self.clean.clear();
    }

    /// Reads the header from the disk again, to see whether it is damaged.
    pub fn check_header(&mut self) -> Result<()> {
        if !self.new {
            Header::decode(&*self.read(0, self.view)?)?;
        }
        Ok(())
    }

    pub fn page(&mut self, no: PageNo) -> Result<&Page> {
        Ok(&**self.find_page(no)?)
    }

    /// A page that stays as it is now, whatever is changed after this.
    pub fn shared(&mut self, no: PageNo) -> Result<Arc<Page>> {
        self.find_page(no).cloned()
    }

    fn find_page(&mut self, no: PageNo) -> Result<&Arc<Page>> {
        self.interrupter.check()?;
        self.check_number(no)?;
        if self.alone {
            self.alone_pages += 1;
            if self.alone_pages > self.alone_limit {
                return Err(Error::Conflict(
                    "the statement would keep others from committing for too long".into(),
                ));
            }
        }
        // Looked up twice because the borrow checker rejects returning the
        // result of the first lookup from only one branch.
        if !self.dirty.is_empty() && self.dirty.contains_key(&no) {
            return Ok(&self.dirty[&no]);
        }
        let key = (no, self.wal.version(no, self.view));
        if self.clean.use_page(&key).is_none() {
            let page = self.read(no, self.view)?;
            self.clean.insert(key, page);
        }
        Ok(self
            .clean
            .use_page(&key)
            .expect("the page was just inserted"))
    }

    /// Returns a page to change. The change is written by the next commit.
    pub fn page_mut(&mut self, no: PageNo) -> Result<&mut Page> {
        if !self.removals.is_empty() {
            // Whatever changes now is not in that list.
            self.removals.remove(&no);
        }
        self.changed_page(no)
    }

    /// Takes the cells at `indexes`, which are in ascending order, out of a page of a
    /// tree. Like [`node::remove_all`], but the commit can then write which cells they
    /// were, and needn't compare the page with what it had.
    pub fn remove_cells<K: Key>(&mut self, no: PageNo, indexes: &[usize]) -> Result<()> {
        let mut cells = match self.dirty.contains_key(&no) {
            true => self.removals.remove(&no),
            false => Some(Vec::new()),
        };
        let sizes = node::remove_all::<K>(self.changed_page(no)?, indexes)?;
        if let Some(mut list) = cells.take()
            && self.bases.contains_key(&no)
        {
            // Each is counted among the cells that are left by then.
            let removed = indexes.iter().zip(sizes).enumerate();
            list.extend(
                removed.map(|(before, (&index, size))| ((index - before) as u16, size as u16)),
            );
            self.removals.insert(no, list);
        }
        Ok(())
    }

    fn changed_page(&mut self, no: PageNo) -> Result<&mut Page> {
        self.interrupter.check()?;
        self.check_number(no)?;
        if !self.dirty.contains_key(&no) {
            let version = self.wal.version(no, self.view);
            let page = match self.clean.remove(&(no, version)) {
                Some(page) => page,
                None => self.read(no, self.view)?,
            };
            if self.writing && self.bases.len() < self.bases_limit {
                self.bases.insert(no, (version, page.clone()));
            }
            self.dirty.insert(no, page);
        }
        let page = self.dirty.get_mut(&no).expect("the page was just inserted");
        // Copies it if a cursor still reads what it had.
        Ok(Arc::make_mut(page))
    }

    /// Finds a page to use: a free one, or else a new one at the end of the
    /// file. It is filled with zeros.
    pub fn allocate(&mut self) -> Result<PageNo> {
        let no = match self.take_free()? {
            Some(no) => no,
            None => {
                let no = self.header.page_count;
                self.header.page_count = no.checked_add(1).ok_or_else(too_many_pages)?;
                no
            }
        };
        self.dirty.insert(no, Arc::new([0; PAGE_SIZE]));
        Ok(no)
    }

    /// Takes a page out of the list of free ones, if there is one.
    fn take_free(&mut self) -> Result<Option<PageNo>> {
        loop {
            let no = self.header.first_free;
            if no == 0 {
                return Ok(None);
            }
            let page = self.page(no)?;
            let next = node::link(page);
            let child = match node::kind(page)? {
                node::Kind::Free => None,
                node::Kind::FreeTree => node::last_child(page)?,
                _ => return Err(Error::corrupt("a page in use is listed as free")),
            };
            let Some(child) = child else {
                self.header.first_free = next;
                return Ok(Some(no));
            };
            let children = node::children(self.page(child)?)?;
            node::remove_last_child(self.page_mut(no)?)?;
            if children.is_empty() {
                return Ok(Some(child));
            }
            self.list_tree(child, &children)?;
        }
    }

    /// Makes all pages of a tree available to [`Pager::allocate`]. Nothing may refer to any
    /// of them any more. Only the root is changed now. Its children come into the list one
    /// after the other, once they are needed, so that a large tree takes no longer than a
    /// small one.
    pub fn free_tree(&mut self, root: PageNo) -> Result<()> {
        let children = node::children(self.page(root)?)?;
        self.list_tree(root, &children)
    }

    /// Puts a page of a tree at the start of the list of free pages, with its children.
    fn list_tree(&mut self, no: PageNo, children: &[PageNo]) -> Result<()> {
        let next = self.header.first_free;
        node::init_free(self.page_mut(no)?, children, next);
        self.header.first_free = no;
        Ok(())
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
    ///
    /// This ends the snapshot. If others can commit, the changes must have
    /// been made after [`Pager::start_writing`].
    pub fn commit(&mut self) -> Result<()> {
        self.commit_part(false)
    }

    /// Like [`Pager::commit`], but can keep the claims if that succeeds, for
    /// something that takes several commits.
    pub fn commit_part(&mut self, keep_claims: bool) -> Result<()> {
        if self.dirty.is_empty() {
            self.rollback();
            return Ok(());
        }
        let result = if self.new {
            self.create().map_err(Error::from)
        } else {
            self.start_writing().and_then(|()| self.append_if_free())
        };
        if let Err(e) = result {
            self.rollback();
            if !self.new && !self.failed && self.wal.state().busy {
                // Removes what was written of the commit. If this doesn't
                // work, the next commit does it.
                let _ = self.start_writing();
                self.stop_writing();
                self.show_synced();
            }
            return Err(e);
        }
        let last = self.wal.last_commit();
        self.bases.clear();
        self.removals.clear();
        for (no, page) in std::mem::take(&mut self.dirty) {
            self.clean.insert((no, self.wal.version(no, last)), page);
        }
        self.stop_writing();
        self.commit_time = self.disk.now().saturating_sub(self.writing_since);
        // The rows stay claimed until others can see the commit.
        self.end_snapshot();
        if self.wal.state().synced < last
            && let Err(e) = self.sync_up_to(last)
        {
            self.failed = true;
            self.rollback();
            return Err(Error::Uncertain(match e {
                Error::Io(e) | Error::Uncertain(e) => e,
                e => std::io::Error::other(e),
            }));
        }
        self.show_synced();
        if !keep_claims {
            self.end();
        }
        // The commit is safe in the log whether or not this works. If it
        // doesn't, the next commit tries again.
        let _ = self.checkpoint(self.checkpoint_size);
        Ok(())
    }

    /// Writes the commit, unless the statement didn't write its claims and another
    /// transaction has one of them.
    fn append_if_free(&mut self) -> Result<()> {
        if !self.alone {
            return self.append_to_log();
        }
        // Whoever claims one of the rows after this has to see the commit.
        self.disk.lock(Lock::Claims, LockKind::Exclusive)?;
        let result = match self.claims.are_free(self.disk.as_mut()) {
            Ok(true) => self.append_to_log(),
            Ok(false) => Err(Error::Conflict(
                "another transaction is changing the same row".into(),
            )),
            Err(e) => Err(e.into()),
        };
        self.disk.unlock(Lock::Claims);
        result
    }

    /// Forgets all changes since the last commit, and ends the snapshot.
    pub fn rollback(&mut self) {
        self.dirty.clear();
        self.removals.clear();
        for (no, (version, page)) in self.bases.drain() {
            // It is still what the page has.
            self.clean.insert((no, version), page);
        }
        if !self.new {
            self.show_synced();
        }
        self.stop_writing();
        self.end();
    }

    fn check_number(&self, no: PageNo) -> Result<()> {
        if no == 0 || no >= self.header.page_count {
            return Err(Error::corrupt(format!("page number {no} is invalid")));
        }
        Ok(())
    }

    /// Reads a page as it was after a commit. What the main file has must not
    /// be newer than that.
    fn read(&mut self, no: PageNo, commit: u64) -> Result<Arc<Page>> {
        self.read_without(no, commit, None)
    }

    /// `copied` is a log that turned out to have been copied to the main file and emptied
    /// since this session last looked. Then the main file has what the log had last of
    /// every page that is read from it.
    fn read_without(
        &mut self,
        no: PageNo,
        commit: u64,
        copied: Option<usize>,
    ) -> Result<Arc<Page>> {
        // The commits that only wrote what they changed, newest first, down to one that
        // wrote the page, or to a version that is in memory or in the main file.
        let mut changes: Vec<Version> = Vec::new();
        let mut before = commit;
        let mut shared = loop {
            let version = self.wal.find(no, before);
            let version = version.filter(|version| Some(version.log) != copied);
            if !changes.is_empty() && (version.is_some() || copied.is_none()) {
                // What this has of the main file in memory may be from before the copy.
                let key = (no, version.map_or(0, |version| version.commit));
                if let Some(page) = self.clean.use_page(&key) {
                    break page.clone();
                }
            }
            match version {
                None => break self.read_main(no)?,
                Some(version) if version.is_changes() && no != 0 => {
                    changes.push(version);
                    before = version.commit - 1;
                }
                Some(version) => {
                    let mut shared = Arc::new([0; PAGE_SIZE]);
                    let page = Arc::get_mut(&mut shared).expect("nothing else has it yet");
                    let disk = self.disk.as_mut();
                    if let Place::Gone(log) = self.wal.read_version(disk, no, &version, page)? {
                        return self.read_copied(no, commit, log, copied);
                    }
                    check_seal(no, page)?;
                    break shared;
                }
            }
        };
        if changes.is_empty() {
            return Ok(shared);
        }
        let mut bytes = [0; PAGE_SIZE];
        for version in changes.iter().rev() {
            let disk = self.disk.as_mut();
            if let Place::Gone(log) = self.wal.read_version(disk, no, version, &mut bytes)? {
                return self.read_copied(no, commit, log, copied);
            }
            let page = Arc::make_mut(&mut shared);
            if delta::apply(page, &bytes[..version.changes_length()]).is_none() {
                return Err(damaged(self.disk.as_ref(), LOGS[version.log]));
            }
        }
        // Whatever is written from here has the checksum of what it is now.
        seal(no, Arc::make_mut(&mut shared));
        Ok(shared)
    }

    /// Reads a page again after something was missing from a log, which is as it should be
    /// if the log has been copied to the main file since this session last looked.
    /// Otherwise it is damage.
    fn read_copied(
        &mut self,
        no: PageNo,
        commit: u64,
        log: usize,
        copied: Option<usize>,
    ) -> Result<Arc<Page>> {
        let now = self.read_state()?;
        if copied.is_some() || self.wal.is_same_log(log, &now) {
            return Err(damaged(self.disk.as_ref(), LOGS[log]));
        }
        self.read_without(no, commit, Some(log))
    }

    /// Reads a page from the main file.
    fn read_main(&mut self, no: PageNo) -> Result<Arc<Page>> {
        let mut shared = Arc::new([0; PAGE_SIZE]);
        let page = Arc::get_mut(&mut shared).expect("nothing else has it yet");
        let result = self.disk.read(FileId::Main, offset(no), &mut page[..]);
        result.map_err(|e| match e.kind() {
            std::io::ErrorKind::UnexpectedEof => too_short(),
            _ => e.into(),
        })?;
        check_seal(no, page)?;
        Ok(shared)
    }

    /// Commits by adding the changed pages to the log, or what has changed in them.
    fn append_to_log(&mut self) -> Result<()> {
        let header = (self.header != self.wal.state().header).then(|| self.header.encode());
        let last = self.wal.last_commit();
        // The next log starts with the pages that this one only has changes to, which
        // keeps everybody from committing. So they may be as much as a large commit.
        let only_changes = self.checkpoint_size as usize / PAGE_SIZE * ONLY_CHANGES_LOGS;
        let only_changes = only_changes.max(ONLY_CHANGES);
        // The changes to all pages, one after the other, and for each page where its own
        // end, or the page's raw checksum if it is written as a whole.
        let mut changes = Vec::new();
        let mut parts: Vec<std::result::Result<usize, u32>> = Vec::with_capacity(self.dirty.len());
        // How many pages this commit writes as changes. The log doesn't count them yet.
        let mut as_changes = 0;
        for (no, page) in &mut self.dirty {
            let start = changes.len();
            let limit = only_changes.saturating_sub(as_changes);
            let base = self.bases.get(no).filter(|(version, _)| {
                *version == self.wal.version(*no, last) && !self.wal.needs_page(*no, limit)
            });
            let removals = self.removals.get(no);
            match base {
                Some((_, base))
                    if removals.is_some_and(|cells| delta::removals(cells, &mut changes)) =>
                {
                    debug_assert!({
                        let mut made = **base;
                        delta::apply(&mut made, &changes[start..]).is_some()
                            && made[..PAGE_END] == page[..PAGE_END]
                    });
                    parts.push(Ok(changes.len()));
                    as_changes += 1;
                }
                Some((_, base)) if delta::encode(base, page, &mut changes) => {
                    parts.push(Ok(changes.len()));
                    as_changes += 1;
                }
                _ => {
                    changes.truncate(start);
                    parts.push(Err(seal_once(*no, Arc::make_mut(page))));
                }
            }
        }
        let mut pages: Vec<(PageNo, Written)> = Vec::with_capacity(self.dirty.len() + 1);
        if let Some(header) = &header {
            pages.push((0, Written::Page(header, None)));
        }
        let mut start = 0;
        for ((no, page), part) in self.dirty.iter().zip(parts) {
            pages.push(match part {
                Ok(end) => (*no, Written::Changes(&changes[start..end])),
                Err(raw) => (*no, Written::Page(page, Some(raw))),
            });
            start = part.unwrap_or(start);
        }
        let disk = self.disk.as_mut();
        let result = self.wal.append(disk, &pages, self.header);
        result.map_err(|e| self.append_failed(e))
    }

    /// Makes the first commit, which creates the database. It goes straight
    /// to the main file, which has nothing to lose yet. The header is written
    /// last, because it is what makes the file a database.
    fn create(&mut self) -> std::io::Result<()> {
        let mut write = || {
            for (no, page) in &mut self.dirty {
                seal(*no, Arc::make_mut(page));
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
        let header = self.header;
        let published = self.wal.publish(self.disk.as_mut(), |state| {
            state.header = header;
            state.all_synced();
        });
        if published.is_err() {
            // The database is there, but others would take it for a new one.
            self.failed = true;
        } else {
            self.open_gate();
        }
        published
    }

    /// Copies what the older log holds to the main file, if there is one, and
    /// the current log if it is longer than `limit`. Commits then go to the
    /// other log. Logs that a snapshot still needs are left for later.
    fn checkpoint(&mut self, limit: u64) -> Result<()> {
        debug_assert!(self.snapshot.is_none() && !self.writing);
        while self.wal.older().is_some() || self.wal.is_full(limit) {
            if !self.disk.try_lock(Lock::Checkpoint, LockKind::Exclusive)? {
                // Another session is doing it.
                return Ok(());
            }
            let result = self.copy_older_log(limit);
            self.disk.unlock(Lock::Checkpoint);
            if !result? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// One step of a checkpoint. Returns whether it could be done.
    fn copy_older_log(&mut self, limit: u64) -> Result<bool> {
        // Nobody else can copy a log now, so once one is the older, it stays
        // that, and nothing is added to it. Only then does it make sense to
        // ask who still needs to read from before it.
        let state = self.read_state()?;
        if !self.refresh(state)? {
            return Ok(false);
        }
        self.show_synced();
        if self.wal.older().is_none() {
            self.with_sync_lock(|pager| {
                pager.start_writing()?;
                let switched = pager.switch_logs(limit);
                pager.stop_writing();
                switched
            })?;
        }
        let Some(older) = self.wal.older() else {
            return Ok(true);
        };
        // Snapshots from before the switch may need what the main file has.
        // New ones don't, so the lock doesn't have to be kept.
        let lock = Lock::Snapshots(older);
        if !self.disk.try_lock(lock, LockKind::Exclusive)? {
            return Ok(false);
        }
        self.disk.unlock(lock);

        let id = self.copy_log(older)?;
        self.start_writing()?;
        let mut state = *self.wal.state();
        state.sequence += 1;
        state.logs[older].status = LogStatus::Retired;
        state.header.id = id;
        state.synced_header.id = id;
        state.main_synced = true;
        // This session then learns of it like any other.
        let result = state.write(self.disk.as_mut()).map_err(Error::from);
        let result = result.and_then(|()| self.catch_up());
        debug_assert!(!self.wal.state().busy);
        self.stop_writing();
        result?;
        Ok(true)
    }

    /// Makes commits go to the other log, if nobody else has done that, and if
    /// the current one is long enough. Needs the locks for syncing and for commits.
    fn switch_logs(&mut self, limit: u64) -> Result<()> {
        if self.wal.older().is_some() || !self.wal.is_full(limit) {
            return Ok(());
        }
        // The pages that the current log only has changes to. It can only be copied to the
        // main file once the next log has them as a whole.
        let pages = self.wal.to_carry();
        let last = self.wal.last_commit();
        let result = self.carry(&pages, last);
        if result.is_err() {
            self.wal.abandon_switch(self.disk.as_mut());
            // The commit that they were kept for isn't there.
            for no in pages {
                self.clean.remove(&(no, last + 1));
            }
        }
        result
    }

    /// Makes commits go to the other log, and starts it with `pages` as they were after
    /// the commit `last`, which is the newest.
    fn carry(&mut self, pages: &[PageNo], last: u64) -> Result<()> {
        let begun = self.wal.begin_switch(self.disk.as_mut(), pages.len());
        let mut switch = begun.map_err(|e| self.append_failed(e))?;
        let mut carried = Vec::with_capacity(pages.len().min(CARRIED_AT_ONCE));
        for pages in pages.chunks(CARRIED_AT_ONCE) {
            for &no in pages {
                carried.push((no, self.newest_sealed(no, last)?));
            }
            let pages: Vec<_> = carried.iter().map(|(no, page)| (*no, &**page)).collect();
            let result = self.wal.carry(self.disk.as_mut(), &mut switch, &pages);
            result.map_err(|e| self.append_failed(e))?;
            for (no, page) in carried.drain(..) {
                // It is the same as after the last commit, under the number of the next.
                self.clean.remove(&(no, self.wal.version(no, last)));
                self.clean.insert((no, last + 1), page);
            }
        }
        let ended = self.wal.end_switch(self.disk.as_mut(), switch);
        ended.map_err(|e| self.append_failed(e))
    }

    /// A page as it was after `commit`, with the checksum of what it has.
    fn newest_sealed(&mut self, no: PageNo, commit: u64) -> Result<Arc<Page>> {
        let version = self.wal.version(no, commit);
        let Some(page) = self.clean.use_page(&(no, version)) else {
            return self.read(no, commit);
        };
        // What was made of changes in memory has an old checksum.
        let mut page = page.clone();
        seal(no, Arc::make_mut(&mut page));
        Ok(page)
    }

    /// Copies the pages in the older log to the main file, and returns the id
    /// that this has given it.
    ///
    /// Until the main file has been synced the log keeps everything, so this
    /// can fail or be interrupted at any point and be done again. Until then,
    /// others read these pages from the log too.
    fn copy_log(&mut self, older: usize) -> Result<u64> {
        // As of the log's last commit, even if the other log has newer pages:
        // the main file's id promises exactly this state.
        let LogState {
            last_commit,
            generation,
            ..
        } = self.wal.state().logs[older];
        // Pages that follow each other are written at once, which takes less time.
        let mut bytes = Vec::new();
        let mut next = 0;
        if !self.wal.is_carried(older) {
            return Err(damaged(self.disk.as_ref(), LOGS[older]));
        }
        for (no, _) in self.wal.copied(older) {
            if no == 0 {
                continue;
            }
            if !bytes.is_empty() && (no != next || bytes.len() >= COPIED_AT_ONCE * PAGE_SIZE) {
                let first = next - (bytes.len() / PAGE_SIZE) as PageNo;
                self.disk.write(FileId::Main, offset(first), &bytes)?;
                bytes.clear();
            }
            // What this session has in memory of the log is what the log has.
            let version = self.wal.find(no, last_commit);
            let commit = version.map_or(0, |version| version.commit);
            match self.clean.use_page(&(no, commit)) {
                Some(page) => {
                    bytes.extend_from_slice(&page[..]);
                    if version.is_some_and(|version| version.is_changes()) {
                        // What was made of changes in memory has an old checksum.
                        let start = bytes.len() - PAGE_SIZE;
                        let page = (&mut bytes[start..]).try_into();
                        seal(no, page.expect("it is a page"));
                    }
                }
                None => bytes.extend_from_slice(&self.read(no, last_commit)?[..]),
            }
            next = no + 1;
        }
        if !bytes.is_empty() {
            let first = next - (bytes.len() / PAGE_SIZE) as PageNo;
            self.disk.write(FileId::Main, offset(first), &bytes)?;
        }
        let header = Header {
            id: generation,
            ..Header::decode(&*self.read(0, last_commit)?)?
        };
        self.disk.write(FileId::Main, 0, &header.encode()[..])?;
        self.disk.sync(FileId::Main)?;
        Ok(generation)
    }

    /// Writes the database as the snapshot has it to a new file.
    pub fn back_up(&mut self, file: &mut dyn Write) -> Result<()> {
        // Not the same id, so that no log of the one is taken for one of the other.
        let header = Header {
            id: random(),
            ..self.header
        };
        file.write_all(&header.encode()[..])?;
        // An empty file would be a new database, rather than an unfinished copy.
        file.flush()?;
        for no in 1..self.header.page_count {
            self.interrupter.check()?;
            let page = self.read(no, self.view)?;
            file.write_all(&page[..])?;
        }
        Ok(())
    }

    /// Puts a compact copy in the place of the main file. `copy` has to make it, with
    /// [`Pager::write_copy`], and return the root page of its catalog. There is a snapshot
    /// while it does. Fails with [`Error::InUse`] if anybody else has the database open.
    pub fn compact(&mut self, copy: impl FnOnce(&mut Pager) -> Result<PageNo>) -> Result<()> {
        self.check_usable()?;
        self.rollback();
        // Nobody can open it until this is done.
        self.disk.lock(Lock::Gate, LockKind::Exclusive)?;
        self.gate = true;
        self.disk.unlock(Lock::Open);
        let result = match self.disk.try_lock(Lock::Open, LockKind::Exclusive) {
            Ok(true) => {
                let result = self.compact_alone(copy);
                if self.failed {
                    // What the folder says may be about the old file. The next to open the
                    // database finds out again what there is. This can't be used any more.
                    self.disk.remove_folder();
                    self.gate = false;
                    self.closed = true;
                    return result.and_then(|()| self.check_usable());
                }
                self.disk.unlock(Lock::Open);
                result
            }
            Ok(false) => Err(Error::InUse),
            Err(e) => Err(e.into()),
        };
        // Nobody can have it exclusively, because that needs the gate.
        if let Err(e) = self.disk.lock(Lock::Open, LockKind::Shared) {
            // Others don't see any more that this has it open, so it is as good as closed.
            self.failed = true;
            self.closed = true;
            self.open_gate();
            return Err(e.into());
        }
        self.open_gate();
        if !self.failed {
            self.begin()?;
            self.end();
        }
        result
    }

    /// The part of this for which nobody else can have the database open.
    fn compact_alone(&mut self, copy: impl FnOnce(&mut Pager) -> Result<PageNo>) -> Result<()> {
        // No log may be left, because it would be for the old file.
        let removed = self.remove_logs();
        self.start_again()?;
        removed?;
        if !self.wal.is_empty() {
            return Err(Error::Io(std::io::Error::other(
                "the logs couldn't be copied to the main file",
            )));
        }
        let result = self.write_compact(copy);
        let result = result.and_then(|()| {
            // Otherwise a log could come back after a power failure.
            self.disk.sync_directory()?;
            self.disk.replace_main()?;
            // If this fails, the next commit does it, before it writes to a log. Until then,
            // the old file is as good as the new one.
            let _ = self.disk.sync_directory();
            Ok(())
        });
        if result.is_err() {
            self.disk.remove_compact();
        }
        self.start_again()?;
        result
    }

    /// Reads the files again, as after opening them.
    fn start_again(&mut self) -> Result<()> {
        self.clean.clear();
        let result = self.recover();
        self.failed |= result.is_err();
        result
    }

    fn write_compact(&mut self, copy: impl FnOnce(&mut Pager) -> Result<PageNo>) -> Result<()> {
        self.disk.remove_compact();
        // Shows whose the file is, if this is interrupted. It isn't a database yet.
        self.disk.write(FileId::Compact, 0, MAGIC)?;
        self.copied = 1;
        self.begin()?;
        let result = copy(self);
        let header = self.header;
        self.end();
        let header = Header {
            page_count: self.copied,
            catalog_root: result?,
            id: random(),
            first_free: 0,
            schema_version: header.schema_version.wrapping_add(1),
        };
        self.disk.write(FileId::Compact, 0, &header.encode()[..])?;
        self.disk.sync(FileId::Compact)?;
        Ok(())
    }

    /// The number of the next page for the compact copy.
    pub fn allocate_copy(&mut self) -> Result<PageNo> {
        let no = self.copied;
        self.copied = no.checked_add(1).ok_or_else(too_many_pages)?;
        Ok(no)
    }

    /// Writes a page of the compact copy.
    pub fn write_copy(&mut self, no: PageNo, page: &mut Page) -> Result<()> {
        seal(no, page);
        Ok(self.disk.write(FileId::Compact, offset(no), &page[..])?)
    }

    /// Lets the same people use a new file with the same data, as far as possible.
    pub fn share(&mut self, file: &File) {
        self.disk.share(file);
    }

    /// Forgets uncommitted changes. If nobody else has the database open, this
    /// brings the main file up to date and removes the logs and the lock
    /// folder. If that fails, the logs stay, and the next open does the work
    /// instead.
    pub fn close(&mut self) -> Result<()> {
        if std::mem::replace(&mut self.closed, true) {
            return Ok(());
        }
        self.rollback();
        if !self.gate {
            self.disk.lock(Lock::Gate, LockKind::Exclusive)?;
            self.gate = true;
        }
        self.disk.unlock(Lock::Open);
        let last = self.disk.try_lock(Lock::Open, LockKind::Exclusive)?;
        let mut result = self.check_usable();
        if last {
            if result.is_ok() && !self.new {
                result = self.remove_logs();
            }
            self.disk.remove_folder();
        } else {
            self.disk.unlock(Lock::Gate);
        }
        result
    }

    /// Copies everything to the main file, and removes the logs.
    fn remove_logs(&mut self) -> Result<()> {
        // Catches up with what others did before they closed the database.
        self.start_writing()?;
        self.stop_writing();
        self.checkpoint(0)?;
        if self.wal.is_empty() {
            for (index, log) in LOGS.into_iter().enumerate() {
                if self.wal.state().logs[index].status != LogStatus::Absent {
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

fn too_many_pages() -> Error {
    Error::Limit("the database has too many pages".into())
}

fn too_short() -> Error {
    Error::corrupt("the file is shorter than it should be")
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::storage::btree;
    use crate::testing::Random;
    use crate::testing::interleave::interleave;
    use crate::testing::sim_disk::{Fault, SimDisk};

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

    /// Several sessions commit random pages, and take snapshots at random
    /// moments. Each has to see what its snapshot had, through other sessions'
    /// commits, switches of the log and checkpoints.
    #[test]
    fn a_snapshot_stays_as_it_was() {
        const PAGES: usize = 12;
        let (mut both, mut old) = (0, 0);
        for seed in 0..40 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let open = || {
                let mut pager = open(&disk);
                pager.set_checkpoint_size(40_000);
                pager
            };
            let mut first = open();
            for _ in 0..PAGES {
                first.allocate().unwrap();
            }
            first.set_catalog_root(1);
            first.commit().unwrap();
            // Each session with what it has to see, if it has a snapshot.
            let mut sessions = vec![(first, None), (open(), None), (open(), None)];
            let mut latest = [0; PAGES];
            for round in 1..200 {
                let (pager, snapshot) = &mut sessions[random.below(3) as usize];
                match random.below(6) {
                    0 if snapshot.is_none() => {
                        pager.begin().unwrap();
                        *snapshot = Some(latest);
                    }
                    1 if snapshot.is_some() => {
                        pager.end();
                        *snapshot = None;
                    }
                    2 if snapshot.is_none() => {
                        // Leaves, and comes back knowing nothing.
                        pager.close().unwrap();
                        *pager = open();
                    }
                    _ if snapshot.is_none() => {
                        pager.start_writing().unwrap();
                        for _ in 0..=random.below(3) {
                            let index = random.below(PAGES as u64) as usize;
                            let page = pager.page_mut(index as u32 + 1).unwrap();
                            assert_eq!(page[7], latest[index], "{seed}, {round}");
                            page[7] = round;
                            latest[index] = round;
                        }
                        pager.commit().unwrap();
                        both += u32::from(pager.wal.older().is_some());
                    }
                    _ => {}
                }
                for (pager, snapshot) in &mut sessions {
                    // A few pages, so that others stay in the cache unseen.
                    let index = random.below(PAGES as u64) as usize;
                    if let Some(expected) = snapshot {
                        let found = pager.page(index as u32 + 1).unwrap()[7];
                        assert_eq!(found, expected[index], "{seed}, {round}");
                        old += u32::from(found != latest[index]);
                    } else if random.below(3) == 0 {
                        pager.begin().unwrap();
                        let found = pager.page(index as u32 + 1).unwrap()[7];
                        assert_eq!(found, latest[index], "{seed}, {round}");
                        pager.end();
                    }
                }
            }
            drop(sessions);
            assert!(!disk.has_folder() && !LOGS.iter().any(|&log| disk.exists(log)));
            let mut pager = open();
            for (index, expected) in latest.iter().enumerate() {
                assert_eq!(pager.page(index as u32 + 1).unwrap()[7], *expected);
            }
        }
        assert!(both > 100 && old > 100, "{both}, {old}");
    }

    /// Sessions take snapshots while others commit, switch logs and copy them.
    /// A snapshot has to have exactly what some commit left.
    #[test]
    fn snapshots_are_consistent_at_any_moment() {
        const PAGES: u32 = 8;
        for seed in 0..400 {
            let disk = SimDisk::new();
            let mut pager = open(&disk);
            for _ in 0..PAGES {
                pager.allocate().unwrap();
            }
            pager.set_catalog_root(1);
            pager.commit().unwrap();
            // What the pages have after each commit. The commits that start a log aren't
            // here, because they change nothing.
            let history = Mutex::new(BTreeMap::from([(0, [0; PAGES as usize])]));
            let after = |commit: u64| {
                let history = history.lock().unwrap();
                *history.range(..=commit).next_back().unwrap().1
            };
            interleave(&disk, seed, 4, |index, disk| {
                let mut random = Random::new(seed * 4 + index as u64);
                let mut pager = open(&disk);
                pager.set_checkpoint_size(5_000);
                for round in 0..12 {
                    if index < 2 {
                        let no = random.below(PAGES.into()) as u32 + 1;
                        pager.start_writing().unwrap();
                        let last = pager.wal.last_commit();
                        let mut pages = after(last);
                        pages[no as usize - 1] = index as u8 * 100 + round + 1;
                        pager.page_mut(no).unwrap()[7] = pages[no as usize - 1];
                        // Others can see it before this returns.
                        history.lock().unwrap().insert(last + 1, pages);
                        pager.commit().unwrap();
                    } else {
                        pager.clean.clear();
                        pager.begin().unwrap();
                        let commit = pager.view;
                        let expected = after(commit);
                        for no in 1..=PAGES {
                            let found = pager.page(no).unwrap()[7];
                            assert_eq!(found, expected[no as usize - 1], "{seed}");
                        }
                        pager.end();
                    }
                }
                pager.close().unwrap();
            });
        }
    }

    /// Commits go to the other log just when a session is about to take the
    /// lock for snapshots of the first. It must not end up with that lock and
    /// a snapshot of the second.
    #[test]
    fn a_snapshot_has_the_lock_for_its_log() {
        let disk = SimDisk::new();
        let mut writer = open(&disk);
        // Two commits make a log long enough.
        writer.set_checkpoint_size(5_000);
        for _ in 0..3 {
            writer.allocate().unwrap();
        }
        writer.set_catalog_root(1);
        writer.commit().unwrap();
        let mut reader = open(&disk);
        let writer = Arc::new(Mutex::new(writer));
        let commit = {
            let writer = writer.clone();
            move |no| {
                let mut writer = writer.lock().unwrap();
                writer.page_mut(no).unwrap()[7] += 1;
                writer.commit().unwrap();
            }
        };
        commit(1);
        assert_eq!(writer.lock().unwrap().wal.state().current, 0);
        disk.interrupt(Lock::Snapshots(0), {
            let commit = commit.clone();
            move || {
                commit(2);
                commit(3);
            }
        });
        reader.begin().unwrap();
        assert_eq!(reader.wal.state().current, 1);
        // This would be copied to the main file if nobody had a snapshot.
        commit(1);
        commit(2);
        for no in 1..=3 {
            assert_eq!(reader.page(no).unwrap()[7], 1, "page {no}");
        }
        reader.end();
    }

    /// The state may be changing just when a session looks whether a log has
    /// been emptied. That is no damage.
    #[test]
    fn a_state_that_is_changing_is_read_again() {
        let disk = SimDisk::new();
        let mut writer = open(&disk);
        writer.set_checkpoint_size(0);
        writer.allocate().unwrap();
        writer.set_catalog_root(1);
        writer.commit().unwrap();
        let mut holder = open(&disk);
        holder.begin().unwrap();
        writer.page_mut(1).unwrap()[7] = 1;
        writer.commit().unwrap();
        // The page is in the first log, and the snapshot is of the second.
        let mut reader = open(&disk);
        reader.begin().unwrap();
        holder.end();
        writer.checkpoint(0).unwrap();
        let mut file: Box<dyn Disk> = Box::new(disk.clone());
        file.truncate(FileId::Log, 0).unwrap();

        file.open_folder().unwrap();
        let mut good = vec![0; file.length(FileId::State).unwrap() as usize];
        file.read(FileId::State, 0, &mut good).unwrap();
        let torn = vec![0xFF; good.len()];
        file.write(FileId::State, 0, &torn).unwrap();
        disk.interrupt(Lock::Commit, move || {
            file.write(FileId::State, 0, &good).unwrap();
        });
        assert_eq!(reader.page(1).unwrap()[7], 1);
    }

    /// Somebody can be halfway through a change of the state, and keep the lock for commits
    /// for long after that.
    #[test]
    fn reading_does_not_wait_for_a_commit() {
        let disk = SimDisk::new();
        let mut writer = open(&disk);
        writer.allocate().unwrap();
        writer.set_catalog_root(1);
        writer.commit().unwrap();
        let mut reader = open(&disk);

        let mut file: Box<dyn Disk> = Box::new(disk.clone());
        file.open_folder().unwrap();
        let mut good = vec![0; file.length(FileId::State).unwrap() as usize];
        file.read(FileId::State, 0, &mut good).unwrap();
        let mut torn = good.clone();
        *torn.last_mut().unwrap() ^= 1;
        file.write(FileId::State, 0, &torn).unwrap();
        disk.during_sleep(move || file.write(FileId::State, 0, &good).unwrap());
        disk.interrupt(Lock::Commit, || panic!("this takes the lock"));
        reader.begin().unwrap();
        // Closing the database needs the lock.
        disk.interrupt(Lock::Main, || {});
    }

    /// A session that does nothing for a while may miss that both logs were
    /// copied. What it has cached from the main file is then out of date, even
    /// for pages that only the first of them had.
    #[test]
    fn a_session_notices_that_both_logs_were_copied() {
        let disk = SimDisk::new();
        let mut writer = open(&disk);
        writer.set_checkpoint_size(0);
        for _ in 0..2 {
            writer.allocate().unwrap();
        }
        writer.set_catalog_root(1);
        writer.commit().unwrap();
        let (mut idle, mut holder) = (open(&disk), open(&disk));
        idle.begin().unwrap();
        assert_eq!(idle.page(1).unwrap()[7], 0);
        idle.end();

        holder.begin().unwrap();
        for no in 1..=2 {
            writer.page_mut(no).unwrap()[7] = 9;
            writer.commit().unwrap();
        }
        // Reads the logs, but not the pages.
        idle.begin().unwrap();
        idle.end();
        holder.end();
        writer.checkpoint(0).unwrap();
        assert!(writer.wal.is_empty());
        idle.begin().unwrap();
        for no in 1..=2 {
            assert_eq!(idle.page(no).unwrap()[7], 9, "page {no}");
        }
        idle.end();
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
        let root = btree::create::<u64>(&mut pager).unwrap();
        pager.set_catalog_root(root);
        btree::insert(&mut pager, root, &1u64, b"value").unwrap();
        pager.commit().unwrap();
        drop(pager);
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
        // The operations are: take the lock for commits, set the log to busy,
        // create it, sync the main file, sync the directory, make the log
        // longer (which may fail), write its header, sync it, write a frame,
        // tell other sessions, and release the lock. Then: take the lock for
        // syncing and the one for commits, announce the sync, release the
        // second lock, sync the log, take the lock again, and tell others.
        for (operation, usable, uncertain) in [
            (0, true, false),
            (1, true, false),
            (2, true, false),
            (3, false, false),
            (4, false, false),
            (6, true, false),
            (7, false, false),
            (8, true, false),
            (9, false, true),
            (11, false, true),
            (12, false, true),
            (13, false, true),
            (15, false, true),
            (16, false, true),
            (17, false, true),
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
