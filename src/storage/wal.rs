//! The write-ahead log.
//!
//! A commit appends its changed pages to the log, which is then synced. Once
//! that is done, the changes are durable. Sessions that commit at about the
//! same time share a sync. The main file is only updated later, by a
//! checkpoint, which can be repeated from the log if it is interrupted.
//!
//! There are two logs, used in turn. While one is being copied to the main
//! file, or has to wait for that, commits go to the other.
//!
//! A log starts with a header: magic bytes, the format version and page size
//! as `u32`s, the id that the log builds on, the log's generation and the
//! number of the last commit before it as `u64`s, and a `u32` checksum of all
//! that.
//!
//! The id is that of the version of the main file that the log builds on. A
//! checkpoint changes it to the log's generation. A log therefore fits a main
//! file with either: with the second, a checkpoint had at least begun. It
//! doesn't fit any other version, such as an older copy put back from a
//! backup, which would be ruined by adding some newer pages to it. A log that
//! follows one that hasn't been copied yet builds on that one's generation,
//! which is the id that the main file is going to have.
//!
//! Frames follow, one for each page written. A frame is a header, then the
//! page. Its header has the page number and a `u32` that is 1 in the last
//! frame of a commit and otherwise 0, then as `u64`s the commit's number, the
//! log's generation and the last commit that was known to be synced, then a
//! `u32` checksum of the frame. Commits are numbered from one log to the next.
//!
//! The header is synced before any frame is written. A file without a valid
//! header therefore either has no commits, and nothing else in it, or it is
//! damaged or not a log. A log is only started once all commits in the one
//! before are synced.
//!
//! After the last frame there can be zeros, which are no valid frame. The log
//! grows ahead of its use, because a sync is much faster if the file's length
//! hasn't changed.
//!
//! Each new log has a random generation. It tells the log's own frames from
//! what an earlier log might have left in the same place on the disk.

use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::io;
use std::sync::Arc;

use super::cache::PageHasher;
use super::checksum::{self, Zeros, crc32c};
use super::disk::{Disk, FileId, LOGS};
use super::pager::{Header as MainHeader, PAGE_SIZE, Page, PageNo, random};
use super::state::{LogState, LogStatus, State};
use crate::error::{Error, Result};

const MAGIC: &[u8; 8] = b"TRADEWAL";
const VERSION: u32 = 1;
/// The sizes of the log's header and of a frame's. Both end with a checksum.
const HEADER: usize = 44;
const FRAME_HEADER: usize = 36;
const FRAME: usize = FRAME_HEADER + PAGE_SIZE;

/// The least and the most to make the log longer by at a time.
const MIN_GROWTH: u64 = 8 * FRAME as u64;
const MAX_GROWTH: u64 = 1024 * 1024;

/// How many frames of a commit to write at once. Few in the tests, so that small commits
/// are interrupted between them too.
const AT_ONCE: usize = if cfg!(test) { 2 } else { 64 };

pub struct Wal {
    /// The newest state that this session knows of.
    state: State,
    /// Which part of each log is in `pages`: the log's generation, and how far
    /// it has been read.
    read: [(u64, u64); 2],
    /// Where the versions of each page are, oldest first.
    pages: HashMap<PageNo, Vec<Version>, BuildHasherDefault<PageHasher>>,
    /// Pages that other sessions committed, with their commits, from when this caught up
    /// with them. It had to read them for that, and is likely to need some of them.
    fresh: Vec<(PageNo, u64, Arc<Page>)>,
}

/// A version of a page in a log.
#[derive(Clone, Copy)]
struct Version {
    commit: u64,
    /// The index of the log.
    log: usize,
    /// Where in the log the page starts.
    offset: u64,
}

/// Where a page is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// In a log, from which it has been read.
    Log,
    /// In the main file.
    Main,
    /// It was in this log, but isn't any more. If the log has been copied and
    /// emptied since, the page is in the main file. Otherwise it is damaged.
    Gone(usize),
}

/// What has happened to the main file since this session last looked.
pub enum MainFile {
    Unchanged,
    /// These versions of pages have been copied to it.
    Has(Vec<(PageNo, u64)>),
    /// Any page may be different.
    Changed,
}

/// Why a commit could not be added to the log.
pub struct AppendError {
    pub error: io::Error,
    pub outcome: Outcome,
}

/// What a failure to add a commit to the log leaves behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The log is as it was before, so work can go on.
    Unchanged,
    /// The commit isn't in the log, but the log can't be used any more.
    Unusable,
    /// The commit may be in the log, or not. The next open finds out.
    Unknown,
}

/// How many pages of others' commits are kept when catching up with them.
const FRESH_PAGES: usize = 256;

struct Header {
    base: u64,
    generation: u64,
    /// The last commit before this log.
    start: u64,
}

struct Frame {
    page_no: PageNo,
    last: bool,
    commit: u64,
    generation: u64,
    synced: u64,
}

/// What is in a log's file.
struct Contents {
    header: Header,
    last_commit: u64,
    length: u64,
    /// The pages of complete commits: number, commit and offset, in order.
    pages: Vec<(PageNo, u64, u64)>,
}

impl Contents {
    fn has_commits(&self) -> bool {
        self.last_commit > self.header.start
    }
}

impl Wal {
    /// Knows nothing yet. [`Wal::refresh`] changes that.
    pub fn new() -> Wal {
        Wal {
            state: State::default(),
            read: [(0, 0); 2],
            pages: HashMap::default(),
            fresh: Vec::new(),
        }
    }

    /// Reads the commits in a database's logs, if it has any, and removes what
    /// was left unfinished. For the first session to open the database. `id`
    /// is `None` for a new database, whose logs can't have any commits.
    pub fn recover(disk: &mut dyn Disk, id: Option<u64>) -> Result<Wal> {
        // Both are checked before either is changed.
        let found = [read_log(disk, FileId::Log)?, read_log(disk, FileId::Log2)?];
        let order = check_order(disk, &found, id)?;

        let mut wal = Wal::new();
        for (index, file) in LOGS.into_iter().enumerate() {
            if !disk.exists(file) {
                continue;
            }
            wal.state.logs[index].status = LogStatus::Empty;
            // Remove an unfinished commit, or a log that never got to its
            // first.
            let length = match &found[index] {
                Some(contents) if order.contains(&index) => contents.length,
                _ => 0,
            };
            if length < disk.length(file)? {
                disk.truncate(file, length)?;
            }
            // The commits may only be in the system's memory, if the last
            // program was killed before its sync, or if that failed. A
            // checkpoint is about to rely on them. They are written again
            // because after a failed sync, the system may consider them
            // written, and not try any more.
            rewrite(disk, file, length)?;
            // For the trimming, this matters for the same reason as in
            // `append`.
            disk.sync(file)?;
        }
        for index in order {
            let Some(contents) = &found[index] else {
                continue;
            };
            wal.state.logs[index] = LogState {
                status: LogStatus::InUse,
                generation: contents.header.generation,
                start: contents.header.start,
                last_commit: contents.last_commit,
                length: contents.length,
                file_length: contents.length,
                entry_synced: false,
            };
            wal.read[index] = (contents.header.generation, contents.length);
            for &(no, commit, offset) in &contents.pages {
                wal.add_version(no, commit, index, offset);
            }
            wal.state.last_commit = contents.last_commit;
            wal.state.current = index;
        }
        Ok(wal)
    }

    /// Writes the first state, once the header is known. Nobody else may have
    /// the database open.
    pub fn publish_first(&mut self, disk: &mut dyn Disk, header: MainHeader) -> io::Result<()> {
        self.state.sequence = 1;
        self.state.header = header;
        self.state.all_synced();
        self.state.write_first(disk)
    }

    /// Changes the state for every session. Needs the lock for commits.
    pub fn publish(
        &mut self,
        disk: &mut dyn Disk,
        change: impl FnOnce(&mut State),
    ) -> io::Result<()> {
        let mut state = self.state;
        state.sequence += 1;
        change(&mut state);
        state.write(disk)?;
        self.state = state;
        Ok(())
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    /// Catches up with other sessions. Returns `None` if the state is out of
    /// date, because a log that it mentions has been emptied since. That can't
    /// happen to whoever holds the lock for commits.
    pub fn refresh(&mut self, disk: &mut dyn Disk, state: State) -> Result<Option<MainFile>> {
        let main_file = self.main_file(&state);
        for (index, log) in state.logs.iter().enumerate() {
            if log.status != LogStatus::InUse || self.read[index].0 != log.generation {
                if self.read[index].1 > 0 {
                    self.forget(index);
                }
                self.read[index] = (log.generation, 0);
            }
        }
        for index in [1 - state.current, state.current] {
            let log = &state.logs[index];
            if log.status == LogStatus::InUse && !self.read_new(disk, index, log)? {
                return Ok(None);
            }
        }
        self.state = state;
        Ok(Some(main_file))
    }

    /// The pages that [`Wal::refresh`] has read since this was last called, with the
    /// commits that wrote them. Their checksums were right.
    pub fn take_fresh(&mut self) -> Vec<(PageNo, u64, Arc<Page>)> {
        std::mem::take(&mut self.fresh)
    }

    /// Compares a new state with the one that this session knew of.
    fn main_file(&self, state: &State) -> MainFile {
        if state.header.id == self.state.header.id {
            return MainFile::Unchanged;
        }
        // It is enough to know the log that was copied, if there was only one
        // and all of it has been read.
        let copied = (0..2).find(|&index| {
            let log = &state.logs[index];
            log.status == LogStatus::Retired
                && log.generation == state.header.id
                && self.read[index] == (log.generation, log.length)
                && self.state.logs[1 - index].status != LogStatus::InUse
        });
        match copied {
            Some(index) => MainFile::Has(self.newest_in(index)),
            None => MainFile::Changed,
        }
    }

    /// Reads the commits that have been added to a log. Returns whether they
    /// were there.
    fn read_new(&mut self, disk: &mut dyn Disk, index: usize, log: &LogState) -> Result<bool> {
        let mut offset = self.read[index].1.max(HEADER as u64);
        let mut bytes = vec![0; FRAME];
        while offset < log.length {
            match disk.read(LOGS[index], offset, &mut bytes) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
                result => result?,
            }
            let frame = decode_frame(&bytes)
                .filter(|frame| frame.generation == log.generation)
                .filter(|frame| frame.commit > log.start && frame.commit <= log.last_commit);
            let Some(frame) = frame else {
                return Ok(false);
            };
            self.add_version(
                frame.page_no,
                frame.commit,
                index,
                offset + FRAME_HEADER as u64,
            );
            if self.fresh.len() < FRESH_PAGES {
                let mut page = Arc::new([0; PAGE_SIZE]);
                let copy = Arc::get_mut(&mut page).expect("nothing else has it yet");
                copy.copy_from_slice(&bytes[FRAME_HEADER..]);
                self.fresh.push((frame.page_no, frame.commit, page));
            }
            offset += bytes.len() as u64;
            self.read[index].1 = offset;
        }
        Ok(true)
    }

    /// To be called in the order of the commits.
    fn add_version(&mut self, no: PageNo, commit: u64, log: usize, offset: u64) {
        let versions = self.pages.entry(no).or_default();
        // A commit has each page once, unless the file was tampered with.
        versions.retain(|version| version.commit != commit);
        versions.push(Version {
            commit,
            log,
            offset,
        });
    }

    /// Forgets the pages in a log.
    fn forget(&mut self, log: usize) {
        self.pages.retain(|_, versions| {
            versions.retain(|version| version.log != log);
            !versions.is_empty()
        });
    }

    /// The number of the last commit.
    pub fn last_commit(&self) -> u64 {
        self.state.last_commit
    }

    /// Whether there are no commits in the logs.
    pub fn is_empty(&self) -> bool {
        !self.state.logs.iter().any(LogState::has_commits)
    }

    /// The size in bytes of the log that commits go to, or 0 if it has none.
    pub fn length(&self) -> u64 {
        let log = &self.state.logs[self.state.current];
        if log.has_commits() { log.length } else { 0 }
    }

    /// The newest version of a page that isn't newer than `commit`.
    fn find(&self, no: PageNo, commit: u64) -> Option<Version> {
        let versions = self.pages.get(&no)?;
        let newer = versions.iter().rev();
        newer.copied().find(|version| version.commit <= commit)
    }

    /// The commit that wrote a page as it was after `commit`, or 0 if that is
    /// in the main file.
    pub fn version(&self, no: PageNo, commit: u64) -> u64 {
        self.find(no, commit).map_or(0, |version| version.commit)
    }

    /// Reads a page as it was after `commit`, if that is in a log.
    pub fn read(
        &self,
        disk: &mut dyn Disk,
        no: PageNo,
        commit: u64,
        page: &mut Page,
    ) -> io::Result<Place> {
        let Some(version) = self.find(no, commit) else {
            return Ok(Place::Main);
        };
        let log = &self.state.logs[version.log];
        let mut bytes = vec![0; FRAME];
        let file = LOGS[version.log];
        match disk.read(file, version.offset - FRAME_HEADER as u64, &mut bytes) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {}
            result => {
                result?;
                let intact = decode_frame(&bytes).is_some_and(|frame| {
                    (frame.generation, frame.commit, frame.page_no)
                        == (log.generation, version.commit, no)
                });
                if intact {
                    page.copy_from_slice(&bytes[FRAME_HEADER..]);
                    return Ok(Place::Log);
                }
            }
        }
        Ok(Place::Gone(version.log))
    }

    /// Whether a log is still what it was when this session last looked.
    pub fn is_same_log(&self, log: usize, now: &State) -> bool {
        let (then, now) = (&self.state.logs[log], &now.logs[log]);
        (then.status, then.generation) == (now.status, now.generation)
    }

    /// The index of the log that has to be copied to the main file, if there
    /// is one.
    pub fn older(&self) -> Option<usize> {
        let older = 1 - self.state.current;
        self.state.logs[older].has_commits().then_some(older)
    }

    /// The pages in a log, in order, each with its newest version there.
    pub fn newest_in(&self, log: usize) -> Vec<(PageNo, u64)> {
        let newest = |versions: &[Version]| {
            let mut versions = versions.iter().rev();
            versions.find(|version| version.log == log).copied()
        };
        let pages = self.pages.iter();
        let mut pages: Vec<_> = pages
            .filter_map(|(&no, versions)| Some((no, newest(versions)?.commit)))
            .collect();
        pages.sort_unstable();
        pages
    }

    /// Removes what a session that failed or was killed left at the end of the
    /// current log. Needs the locks for syncing and for commits. If the sync
    /// fails, the logs can't be used any more.
    pub fn clean_up(&mut self, disk: &mut dyn Disk) -> std::result::Result<(), AppendError> {
        let index = self.state.current;
        let file = LOGS[index];
        let mut log = self.state.logs[index];
        if log.status == LogStatus::InUse {
            // Without a sync, the frames could turn up among those of the
            // next commit after a crash, and pass for part of it.
            disk.truncate(file, log.length).map_err(unchanged)?;
            log.file_length = log.length;
            self.sync_all(disk)?;
        } else if disk.exists(file) {
            if log.status == LogStatus::Absent {
                // It was created by the session that was killed, or else by
                // some other program.
                read_log(disk, file).map_err(|e| unchanged(io::Error::other(e)))?;
            }
            log.status = LogStatus::Retired;
            log.entry_synced = false;
        }
        self.publish(disk, |state| {
            state.logs[index] = log;
            state.busy = false;
        })
        .map_err(unchanged)
    }

    /// Prepares for a sync of all commits so far, and notes that it is about to
    /// happen. Needs the locks for syncing and for commits. After this, others
    /// can commit again.
    pub fn start_sync(&mut self, disk: &mut dyn Disk) -> std::result::Result<(), AppendError> {
        if self.state.syncing {
            // The last sync may have failed. The system may then consider the
            // commits written, so that another sync would do nothing.
            self.rewrite_unsynced(disk)?;
        }
        self.publish(disk, |state| state.syncing = true)
            .map_err(unchanged)
    }

    /// Writes the commits that may not have been synced again. If any are gone,
    /// the logs can't be used any more, because what is added after them would
    /// be lost too.
    fn rewrite_unsynced(&self, disk: &mut dyn Disk) -> std::result::Result<(), AppendError> {
        let (file, log) = (
            LOGS[self.state.current],
            &self.state.logs[self.state.current],
        );
        let mut offset = self.state.synced_length.max(HEADER as u64);
        let mut bytes = vec![0; FRAME];
        while log.status == LogStatus::InUse && offset < log.length {
            let intact = match disk.read(file, offset, &mut bytes) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => false,
                result => {
                    result.map_err(unchanged)?;
                    decode_frame(&bytes).is_some_and(|frame| frame.generation == log.generation)
                }
            };
            if !intact {
                // After a failed sync, some systems go back to what the disk
                // has.
                return Err(AppendError {
                    error: io::Error::other(damaged(disk, file)),
                    outcome: Outcome::Unusable,
                });
            }
            disk.write(file, offset, &bytes).map_err(unchanged)?;
            offset += bytes.len() as u64;
        }
        Ok(())
    }

    /// Syncs all commits while nobody can add any. Needs the locks for syncing
    /// and for commits. If the sync fails, the logs can't be used any more.
    fn sync_all(&mut self, disk: &mut dyn Disk) -> std::result::Result<(), AppendError> {
        self.start_sync(disk)?;
        disk.sync(LOGS[self.state.current])
            .map_err(|error| AppendError {
                error,
                outcome: Outcome::Unusable,
            })?;
        self.publish(disk, State::all_synced).map_err(unchanged)
    }

    /// Makes commits go to the other log, which must have been copied. Needs
    /// the locks for syncing and for commits. If a sync fails, the logs can't
    /// be used any more.
    pub fn switch(&mut self, disk: &mut dyn Disk) -> std::result::Result<(), AppendError> {
        // Whoever finds a commit in the next log relies on all in this one.
        if self.state.syncing || self.state.synced < self.state.last_commit {
            self.sync_all(disk)?;
        }
        let next = 1 - self.state.current;
        let mut log = self.state.logs[next];
        if log.status == LogStatus::Retired {
            // The current log can be copied from now on. By then, the older
            // commits in this one must be gone for good, because they wouldn't
            // fit the main file any more.
            empty(disk, LOGS[next], &mut log)?;
        }
        self.publish(disk, |state| {
            state.logs[next] = log;
            state.current = next;
            state.synced_length = 0;
        })
        .map_err(unchanged)
    }

    /// Adds a commit that writes `pages`, of which there must be at least
    /// one, and tells the other sessions. It still has to be synced. Needs the
    /// lock for commits. `header` is the database's new one.
    ///
    /// If this fails, the log may be left busy, and has to be cleaned up.
    ///
    /// `raws` is what [`checksum::raw`] returns for each of the pages, if the caller has
    /// been through them already.
    pub fn append(
        &mut self,
        disk: &mut dyn Disk,
        pages: &[(PageNo, &Page)],
        raws: Option<&[u32]>,
        header: MainHeader,
    ) -> std::result::Result<(), AppendError> {
        let mut state = self.state;
        let busy = self.publish(disk, |published| {
            published.busy = true;
        });
        busy.map_err(unchanged)?;

        let result = write_commit(disk, &mut state, pages, raws);
        // Even if it failed, the log may have been created, for example.
        let outcome = result.as_ref().err().map(|e| e.outcome);
        // Where a sync does nothing, a commit is as safe as it gets once it is written, and
        // there is no use in taking turns to sync.
        let is_synced = outcome.is_none() && !disk.waits() && !state.syncing;
        let published = self.publish(disk, |published| {
            *published = State {
                sequence: published.sequence,
                // Something may have to be removed, unless the log couldn't even
                // be created.
                busy: outcome.is_some() && state.logs[state.current].status != LogStatus::Absent,
                failed: outcome.is_some_and(|outcome| outcome != Outcome::Unchanged),
                header: match outcome {
                    None => MainHeader {
                        id: state.header.id,
                        ..header
                    },
                    Some(_) => state.header,
                },
                ..state
            };
            if is_synced {
                published.all_synced();
            }
        });
        result?;
        // Without this, the next session to commit would take the commit for
        // one that was interrupted, and remove it.
        published.map_err(|error| AppendError {
            error,
            outcome: Outcome::Unknown,
        })?;

        let log = &state.logs[state.current];
        let first = log.length - (pages.len() * FRAME) as u64;
        self.read[state.current] = (log.generation, log.length);
        for (i, (no, _)) in pages.iter().enumerate() {
            let offset = first + (i * FRAME + FRAME_HEADER) as u64;
            self.add_version(*no, state.last_commit, state.current, offset);
        }
        Ok(())
    }
}

fn unchanged(error: io::Error) -> AppendError {
    AppendError {
        error,
        outcome: Outcome::Unchanged,
    }
}

/// Writes a commit to the current log. Starts the log if it has none of its own
/// yet. Keeps `state` up to date.
fn write_commit(
    disk: &mut dyn Disk,
    state: &mut State,
    pages: &[(PageNo, &Page)],
    raws: Option<&[u32]>,
) -> std::result::Result<(), AppendError> {
    // After a failed sync, there is no telling what is on the disk.
    let sync_failed = |error| AppendError {
        error,
        outcome: Outcome::Unusable,
    };
    let other = state.logs[1 - state.current];
    let log = &mut state.logs[state.current];
    let file = LOGS[state.current];
    match log.status {
        LogStatus::Absent => {
            disk.create_log(file).map_err(unchanged)?;
            *log = LogState {
                status: LogStatus::Empty,
                ..LogState::default()
            };
        }
        LogStatus::Retired => empty(disk, file, log)?,
        LogStatus::Empty | LogStatus::InUse => {}
    }
    if !state.main_synced {
        // What the log builds on has to be durable. If the last user of the
        // database was killed, it may not have got round to syncing what it
        // wrote.
        disk.sync(FileId::Main).map_err(sync_failed)?;
        state.main_synced = true;
    }
    if !log.entry_synced {
        // So does the log's directory entry.
        disk.sync_directory().map_err(sync_failed)?;
        log.entry_synced = true;
    }
    let started = log.status == LogStatus::InUse;
    let start = if started { log.length } else { HEADER as u64 };
    let end = start + (pages.len() * FRAME) as u64;
    // Only a sync is faster for it.
    if end > log.file_length && disk.waits() {
        grow(disk, file, log, end);
    }

    if !started {
        let header = Header {
            // What the main file is going to be by the time that this log is
            // copied to it.
            base: if other.has_commits() {
                other.generation
            } else {
                state.header.id
            },
            generation: random(),
            start: state.last_commit,
        };
        disk.write(file, 0, &encode_header(&header))
            .map_err(unchanged)?;
        disk.sync(file).map_err(sync_failed)?;
        *log = LogState {
            status: LogStatus::InUse,
            generation: header.generation,
            start: header.start,
            last_commit: header.start,
            length: HEADER as u64,
            ..*log
        };
    }

    let commit = state.last_commit + 1;
    // Many frames are written at once, which takes less time than one after the other.
    let mut bytes = Vec::with_capacity(pages.len().min(AT_ONCE) * FRAME);
    for (i, &(page_no, page)) in pages.iter().enumerate() {
        let frame = Frame {
            page_no,
            last: i + 1 == pages.len(),
            commit,
            generation: log.generation,
            synced: state.synced,
        };
        let raw = raws.map_or_else(|| checksum::raw(&page[..]), |raws| raws[i]);
        bytes.extend_from_slice(&encode_frame(&frame, page, raw));
        if bytes.len() == AT_ONCE * FRAME || frame.last {
            let offset = start + (i * FRAME + FRAME - bytes.len()) as u64;
            disk.write(file, offset, &bytes).map_err(unchanged)?;
            bytes.clear();
        }
    }

    log.last_commit = commit;
    log.length = end;
    // It is longer than `grow` left it if that failed. The next commit must
    // not write its zeros over this one.
    log.file_length = log.file_length.max(end);
    state.last_commit = commit;
    Ok(())
}

/// Removes all that is in a log that has been retired.
fn empty(
    disk: &mut dyn Disk,
    file: FileId,
    log: &mut LogState,
) -> std::result::Result<(), AppendError> {
    disk.truncate(file, 0).map_err(|error| AppendError {
        error,
        outcome: Outcome::Unchanged,
    })?;
    // Without this, a crash during a later commit could leave some of its
    // frames among the old ones, which would look like damage.
    disk.sync(file).map_err(|error| AppendError {
        error,
        outcome: Outcome::Unusable,
    })?;
    log.status = LogStatus::Empty;
    log.file_length = 0;
    Ok(())
}

/// Makes a log's file longer than `end`, by more the longer it already is. The commit
/// that goes up to `end` is yet to be written, so there are only zeros after it.
fn grow(disk: &mut dyn Disk, file: FileId, log: &mut LogState, end: u64) {
    let target = end + end.clamp(MIN_GROWTH, MAX_GROWTH);
    let zeros = vec![0; (target - end) as usize];
    // If there is no space for this, there may still be for the commit.
    if disk.write(file, end, &zeros).is_ok() {
        log.file_length = target;
    }
}

/// Reads the complete commits at the start of a log. Returns `None` for one
/// that hasn't been started, or doesn't exist.
fn read_log(disk: &mut dyn Disk, file: FileId) -> Result<Option<Contents>> {
    let file_length = disk.length(file)?;
    let Some(header) = read_header(disk, file, file_length)? else {
        check_is_blank(disk, file, file_length)?;
        return Ok(None);
    };
    let mut contents = Contents {
        last_commit: header.start,
        length: HEADER as u64,
        pages: Vec::new(),
        header,
    };
    // The pages of the commit being read.
    let mut pages = Vec::new();
    // Whether every frame so far has been valid and in its place.
    let mut intact = true;
    let mut synced = 0;
    let mut offset = HEADER as u64;
    let mut bytes = vec![0; FRAME];
    while offset + bytes.len() as u64 <= file_length {
        disk.read(file, offset, &mut bytes)?;
        let frame =
            decode_frame(&bytes).filter(|frame| frame.generation == contents.header.generation);
        let next_commit = contents.last_commit.wrapping_add(1);
        intact &= frame.as_ref().is_some_and(|f| f.commit == next_commit);
        if let Some(frame) = frame {
            synced = synced.max(frame.synced);
            if intact {
                pages.push((frame.page_no, next_commit, offset + FRAME_HEADER as u64));
                if frame.last {
                    contents.pages.append(&mut pages);
                    contents.last_commit = next_commit;
                    contents.length = offset + bytes.len() as u64;
                }
            }
        }
        offset += bytes.len() as u64;
    }
    // A commit that isn't complete may have been interrupted, but not if it
    // is known to have been synced. Then it has been damaged since.
    if contents.last_commit < synced {
        return Err(damaged(disk, file));
    }
    Ok(Some(contents))
}

/// Returns the indexes of the logs that have commits, oldest first. Makes
/// sure that the first builds on the main file, and the second on the first.
fn check_order(
    disk: &dyn Disk,
    found: &[Option<Contents>; 2],
    id: Option<u64>,
) -> Result<Vec<usize>> {
    for (first, second) in [(0, 1), (1, 0)] {
        if let (Some(older), Some(newer)) = (&found[first], &found[second])
            && newer.header.base == older.header.generation
            && newer.header.start != older.last_commit
        {
            // All commits were synced before the newer log was started.
            return Err(damaged(disk, LOGS[first]));
        }
    }

    let with_commits = |index: usize| found[index].as_ref().filter(|c| c.has_commits());
    let order = match (with_commits(0), with_commits(1)) {
        (None, None) => return Ok(Vec::new()),
        (Some(_), None) => vec![0],
        (None, Some(_)) => vec![1],
        (Some(a), Some(b)) if a.header.base == b.header.generation => vec![1, 0],
        // If neither follows the other, this fails below.
        (Some(_), Some(_)) => vec![0, 1],
    };
    // The id that the main file had before the first log was copied, or after
    // one was.
    let mut expected = Vec::new();
    for &index in &order {
        let Some(contents) = with_commits(index) else {
            continue;
        };
        let header = &contents.header;
        if expected.is_empty() {
            expected.push(header.base);
        } else if expected.last() != Some(&header.base) {
            return Err(foreign(disk, LOGS[index]));
        }
        expected.push(header.generation);
    }
    if !id.is_some_and(|id| expected.contains(&id)) {
        return Err(foreign(disk, LOGS[order[0]]));
    }
    Ok(order)
}

pub fn damaged(disk: &dyn Disk, file: FileId) -> Error {
    Error::corrupt(format!("the log {} is damaged", disk.name(file)))
}

fn foreign(disk: &dyn Disk, file: FileId) -> Error {
    Error::corrupt(format!(
        "the log {} belongs to another database, or to another version of this one, \
         such as the one before a backup was restored; move it away if it isn't needed",
        disk.name(file)
    ))
}

/// Refuses a file without a valid header that has anything in it, rather than
/// emptying it. All that an interrupted start of a log can leave is zeros, and
/// the first part of a header.
fn check_is_blank(disk: &mut dyn Disk, file: FileId, file_length: u64) -> Result<()> {
    let mut is_log = true;
    let mut is_blank = true;
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0;
    while offset < file_length {
        let length = (file_length - offset).min(buffer.len() as u64) as usize;
        let mut part = &mut buffer[..length];
        disk.read(file, offset, part)?;
        if offset == 0 {
            is_log = part.starts_with(MAGIC);
            if is_log {
                part = &mut part[HEADER.min(length)..];
            }
        }
        is_blank &= part.iter().all(|&byte| byte == 0);
        offset += length as u64;
    }
    if is_blank {
        return Ok(());
    }
    if is_log {
        return Err(damaged(disk, file));
    }
    Err(Error::corrupt(format!(
        "{} is damaged or not a TradewindDB log, but has the name of this database's log; \
         if it is another program's, move it away",
        disk.name(file)
    )))
}

/// Writes the first part of the log again, without changing it.
fn rewrite(disk: &mut dyn Disk, file: FileId, length: u64) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0;
    while offset < length {
        let part = (length - offset).min(buffer.len() as u64) as usize;
        disk.read(file, offset, &mut buffer[..part])?;
        disk.write(file, offset, &buffer[..part])?;
        offset += part as u64;
    }
    Ok(())
}

/// Reads a log's header, or returns `None` if it isn't valid.
fn read_header(disk: &mut dyn Disk, file: FileId, file_length: u64) -> Result<Option<Header>> {
    let mut bytes = [0; HEADER];
    let length = file_length.min(HEADER as u64) as usize;
    if length > 0 {
        disk.read(file, 0, &mut bytes[..length])?;
    }
    let end = HEADER - 4;
    if length < HEADER
        || bytes[..8] != *MAGIC
        || read_u32(&bytes, 8) != VERSION
        || read_u32(&bytes, end) != crc32c(&[&bytes[..end]])
    {
        return Ok(None);
    }
    if read_u32(&bytes, 12) != PAGE_SIZE as u32 {
        return Err(Error::corrupt(format!(
            "the format of the log {} is not supported",
            disk.name(file)
        )));
    }
    Ok(Some(Header {
        base: read_u64(&bytes, 16),
        generation: read_u64(&bytes, 24),
        start: read_u64(&bytes, 32),
    }))
}

fn encode_header(header: &Header) -> [u8; HEADER] {
    let mut bytes = [0; HEADER];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..12].copy_from_slice(&VERSION.to_le_bytes());
    bytes[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
    bytes[16..24].copy_from_slice(&header.base.to_le_bytes());
    bytes[24..32].copy_from_slice(&header.generation.to_le_bytes());
    bytes[32..40].copy_from_slice(&header.start.to_le_bytes());
    let checksum = crc32c(&[&bytes[..40]]);
    bytes[40..].copy_from_slice(&checksum.to_le_bytes());
    bytes
}

/// `raw` is what [`checksum::raw`] returns for the page.
fn encode_frame(frame: &Frame, page: &Page, raw: u32) -> [u8; FRAME] {
    static PAGE: Zeros = Zeros::new(PAGE_SIZE);
    let mut bytes = [0; FRAME];
    bytes[..4].copy_from_slice(&frame.page_no.to_le_bytes());
    bytes[4..8].copy_from_slice(&u32::from(frame.last).to_le_bytes());
    bytes[8..16].copy_from_slice(&frame.commit.to_le_bytes());
    bytes[16..24].copy_from_slice(&frame.generation.to_le_bytes());
    bytes[24..32].copy_from_slice(&frame.synced.to_le_bytes());
    bytes[FRAME_HEADER..].copy_from_slice(page);
    let checksum = checksum::joined(&[&bytes[..FRAME_HEADER - 4]], raw, &PAGE);
    bytes[FRAME_HEADER - 4..FRAME_HEADER].copy_from_slice(&checksum.to_le_bytes());
    bytes
}

/// Reads a frame's header, or `None` if the frame isn't valid. `bytes` is a
/// whole frame.
fn decode_frame(bytes: &[u8]) -> Option<Frame> {
    if read_u32(bytes, FRAME_HEADER - 4) != frame_checksum(bytes) {
        return None;
    }
    Some(Frame {
        page_no: read_u32(bytes, 0),
        last: read_u32(bytes, 4) == 1,
        commit: read_u64(bytes, 8),
        generation: read_u64(bytes, 16),
        synced: read_u64(bytes, 24),
    })
}

/// The checksum of a frame. It covers the header before it and the page.
fn frame_checksum(bytes: &[u8]) -> u32 {
    crc32c(&[&bytes[..FRAME_HEADER - 4], &bytes[FRAME_HEADER..]])
}

fn read_u32(bytes: &[u8], at: usize) -> u32 {
    let mut value = [0; 4];
    value.copy_from_slice(&bytes[at..at + 4]);
    u32::from_le_bytes(value)
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    let mut value = [0; 8];
    value.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(value)
}
