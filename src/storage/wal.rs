//! The write-ahead log.
//!
//! A commit appends what it changed to the log, which is then synced. Once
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
//! Frames follow, one for each page that a commit changed. A frame is a header, then
//! either the page or only what changed in it, as [`delta`] has it, which builds on the
//! version of the page before the commit. Its header has the page number and a `u32` of
//! flags, then as `u64`s the commit's number, the log's generation and the last commit
//! that was known to be synced, then a `u32` checksum of the frame. Commits are numbered
//! from one log to the next.
//!
//! In the flags, bit 0 is set in the last frame of a commit, and bit 1 if the frame has
//! changes rather than the page. Their length in bytes is then in the bits from 8 on.
//! Bit 2 is set in the frames of a commit that changes nothing, but starts a log with
//! pages that the log before only has changes to.
//!
//! The changes to a page can build on what the main file has, or the other log. So that
//! the main file is never needed for a page while it is being written there, a log is
//! only copied to it once the next log has been started with each page that the first
//! can't make on its own, and those pages aren't copied from the first. A page that a
//! power failure leaves half written in the main file is therefore in the log that it
//! came from as a whole.
//!
//! Version 1 of the format only had whole pages. Its frames are valid in this one, so a
//! log of that version only gets the new number before it is added to.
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
use super::delta;
use super::disk::{Disk, FileId, LOGS};
use super::pager::{Header as MainHeader, PAGE_SIZE, Page, PageNo, random};
use super::state::{LogState, LogStatus, State};
use crate::error::{Error, Result};

const MAGIC: &[u8; 8] = b"TRADEWAL";
const VERSION: u32 = 3;
/// The version that had no changes, only pages.
const PAGES_ONLY: u32 = 1;
/// The sizes of the log's header and of a frame's. Both end with a checksum.
const HEADER: usize = 44;
const FRAME_HEADER: usize = 36;
const FRAME: usize = FRAME_HEADER + PAGE_SIZE;
/// The flags of a frame.
const LAST: u32 = 1;
const CHANGES: u32 = 2;
const CARRIED: u32 = 4;
/// How many frames with changes to a page may follow each other. Reading the page can
/// take all of them, so then the next frame has the page.
const CHAIN: usize = if cfg!(test) { 3 } else { 48 };
/// How much of a log is read at once.
const READ_AT_ONCE: usize = if cfg!(test) { FRAME + 100 } else { 64 * 1024 };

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
    /// What other sessions committed, with the pages and commits, from when this caught up
    /// with them. It had to read that, and is likely to need some of it.
    fresh: Vec<(PageNo, u64, Fresh)>,
    /// Where in each log the commit ends that started it with pages of the log before,
    /// or 0 if there is none.
    carried: [u64; 2],
    /// How many pages a log only has changes to: the log, its generation and the number.
    /// It is counted when it is needed, and then kept up to date.
    only_changes: (usize, u64, usize),
}

/// No log, so that the pages are counted the next time.
const NOT_COUNTED: (usize, u64, usize) = (usize::MAX, 0, 0);

/// A change of the log that commits go to, which has begun. [`Wal::end_switch`] ends it.
pub struct Switch {
    /// What the state is going to be.
    state: State,
    /// How many pages of the log before are still to be written to the new one.
    left: usize,
    /// Where the next of them goes.
    offset: u64,
    /// Those that have been written, and where.
    pages: Vec<(PageNo, u64)>,
}

/// What a commit of another session wrote for a page.
pub enum Fresh {
    Page(Arc<Page>),
    /// What it changed in the version of the page that the commit `base` left, or the
    /// main file has if that is 0.
    Changes {
        base: u64,
        changes: Vec<u8>,
    },
}

/// A version of a page in a log.
#[derive(Clone, Copy)]
pub struct Version {
    pub commit: u64,
    /// The index of the log.
    pub log: usize,
    /// Where in the log the page starts, or the changes to it.
    offset: u64,
    /// The length of the changes, if that is what the log has.
    changes: Option<u32>,
}

impl Version {
    /// Whether the log only has what the commit changed in the page.
    pub fn is_changes(&self) -> bool {
        self.changes.is_some()
    }

    /// How many bytes the changes take, or 0 if the log has the page.
    pub fn changes_length(&self) -> usize {
        self.changes.map_or(0, |length| length as usize)
    }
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

/// What a commit writes for a page.
pub enum Written<'a> {
    /// The page, and what [`checksum::raw`] returns for it, if the caller has been through
    /// it already.
    Page(&'a Page, Option<u32>),
    /// What [`delta::encode`] returns.
    Changes(&'a [u8]),
}

struct Header {
    version: u32,
    base: u64,
    generation: u64,
    /// The last commit before this log.
    start: u64,
}

struct Frame {
    page_no: PageNo,
    last: bool,
    /// Whether the commit only starts a log with pages of the one before.
    carried: bool,
    /// The length of the changes, if the frame has those and not the page.
    changes: Option<u32>,
    commit: u64,
    generation: u64,
    synced: u64,
}

impl Frame {
    /// How many bytes follow the header.
    fn length(&self) -> usize {
        self.changes.map_or(PAGE_SIZE, |length| length as usize)
    }
}

/// Reads the frames of a log one after the other.
struct Reader {
    file: FileId,
    /// Where the log ends.
    end: u64,
    /// Where `bytes` are in the file.
    start: u64,
    bytes: Vec<u8>,
    /// How much of `bytes` has been returned.
    used: usize,
}

impl Reader {
    fn new(file: FileId, offset: u64, end: u64) -> Reader {
        Reader {
            file,
            end,
            start: offset,
            bytes: Vec::new(),
            used: 0,
        }
    }

    /// Where the next frame starts.
    fn offset(&self) -> u64 {
        self.start + self.used as u64
    }

    /// Makes sure that `length` bytes have been read from where the next frame starts.
    /// Returns `false` if the log ends before that.
    fn fill(&mut self, disk: &mut dyn Disk, length: usize) -> io::Result<bool> {
        if self.bytes.len() - self.used >= length {
            return Ok(true);
        }
        let offset = self.offset();
        let left = self.end.saturating_sub(offset);
        if left < length as u64 {
            return Ok(false);
        }
        let more = left.min(READ_AT_ONCE.max(length) as u64) as usize;
        self.bytes.resize(more, 0);
        self.start = offset;
        self.used = 0;
        disk.read(self.file, offset, &mut self.bytes)?;
        Ok(true)
    }

    /// The next frame, all of it, if the log has a valid one there.
    fn next(&mut self, disk: &mut dyn Disk) -> io::Result<Option<(Frame, &[u8])>> {
        if !self.fill(disk, FRAME_HEADER)? {
            return Ok(None);
        }
        let Some(frame) = decode_header(&self.bytes[self.used..]) else {
            return Ok(None);
        };
        let length = FRAME_HEADER + frame.length();
        if !self.fill(disk, length)? {
            return Ok(None);
        }
        let bytes = &self.bytes[self.used..self.used + length];
        if read_u32(bytes, FRAME_HEADER - 4) != frame_checksum(bytes) {
            return Ok(None);
        }
        self.used += length;
        Ok(Some((frame, bytes)))
    }
}

/// What is in a log's file.
struct Contents {
    header: Header,
    last_commit: u64,
    length: u64,
    /// The pages of complete commits, in order, and where they or the changes to them
    /// are.
    pages: Vec<(PageNo, Version)>,
    /// Where the commit ends that started the log with pages of the one before, or 0.
    carried: u64,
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
            carried: [0; 2],
            only_changes: NOT_COUNTED,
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
            wal.carried[index] = contents.carried;
            for &(no, version) in &contents.pages {
                wal.add_version(
                    no,
                    Version {
                        log: index,
                        ..version
                    },
                );
            }
            if contents.header.version != VERSION {
                // Whoever reads the log as an older version finds no valid frame where
                // one is that it doesn't know, and would take it for the end of the log.
                let header = Header {
                    version: VERSION,
                    ..contents.header
                };
                disk.write(LOGS[index], 0, &encode_header(&header))?;
                disk.sync(LOGS[index])?;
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
                self.carried[index] = 0;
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

    /// What [`Wal::refresh`] has read since this was last called, with the pages and the
    /// commits that wrote it, in their order. The checksums were right.
    pub fn take_fresh(&mut self) -> Vec<(PageNo, u64, Fresh)> {
        std::mem::take(&mut self.fresh)
    }

    /// Compares a new state with the one that this session knew of.
    fn main_file(&self, state: &State) -> MainFile {
        if state.header.id == self.state.header.id {
            return MainFile::Unchanged;
        }
        // It is enough to know the log that was copied, if there was only one
        // and all of it has been read. The other one wasn't copied if it had no commits,
        // or is still the same.
        let copied = (0..2).find(|&index| {
            let log = &state.logs[index];
            let (other, now) = (&self.state.logs[1 - index], &state.logs[1 - index]);
            log.status == LogStatus::Retired
                && log.generation == state.header.id
                && self.read[index] == (log.generation, log.length)
                && (other.status != LogStatus::InUse
                    || (now.status, now.generation) == (other.status, other.generation))
        });
        match copied {
            Some(index) => MainFile::Has(self.copied(index)),
            None => MainFile::Changed,
        }
    }

    /// Reads the commits that have been added to a log. Returns whether they
    /// were there.
    fn read_new(&mut self, disk: &mut dyn Disk, index: usize, log: &LogState) -> Result<bool> {
        let offset = self.read[index].1.max(HEADER as u64);
        let mut reader = Reader::new(LOGS[index], offset, log.length);
        while reader.offset() < log.length {
            let offset = reader.offset();
            let next = match reader.next(disk) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
                result => result?,
            };
            let frame = next
                .filter(|(frame, _)| frame.generation == log.generation)
                .filter(|(frame, _)| frame.commit > log.start && frame.commit <= log.last_commit);
            let Some((frame, bytes)) = frame else {
                return Ok(false);
            };
            let rest = &bytes[FRAME_HEADER..];
            if self.fresh.len() < FRESH_PAGES {
                let fresh = match frame.changes {
                    None => {
                        let mut page = Arc::new([0; PAGE_SIZE]);
                        let copy = Arc::get_mut(&mut page).expect("nothing else has it yet");
                        copy.copy_from_slice(rest);
                        Fresh::Page(page)
                    }
                    Some(_) => Fresh::Changes {
                        base: self.version(frame.page_no, frame.commit - 1),
                        changes: rest.to_vec(),
                    },
                };
                self.fresh.push((frame.page_no, frame.commit, fresh));
            }
            self.add_version(
                frame.page_no,
                Version {
                    commit: frame.commit,
                    log: index,
                    offset: offset + FRAME_HEADER as u64,
                    changes: frame.changes,
                },
            );
            self.read[index].1 = reader.offset();
            if frame.carried && frame.last {
                self.carried[index] = reader.offset();
            }
        }
        Ok(true)
    }

    /// To be called in the order of the commits.
    fn add_version(&mut self, no: PageNo, version: Version) {
        let versions = self.pages.entry(no).or_default();
        let counted = version.log == self.only_changes.0;
        let before = counted && only_changes(versions, version.log);
        // A commit has each page once, unless the file was tampered with. The versions
        // are in the order of the commits, so another of the same commit is the last.
        if versions
            .last()
            .is_some_and(|other| other.commit == version.commit)
        {
            versions.pop();
        }
        versions.push(version);
        if counted {
            let after = only_changes(versions, version.log);
            self.only_changes.2 = self.only_changes.2 + usize::from(after) - usize::from(before);
        }
    }

    /// How many pages the current log only has changes to.
    fn count_only_changes(&mut self) -> usize {
        let current = self.state.current;
        let generation = self.state.logs[current].generation;
        if (self.only_changes.0, self.only_changes.1) != (current, generation) {
            let pages = self.pages.values();
            let count = pages
                .filter(|versions| only_changes(versions, current))
                .count();
            self.only_changes = (current, generation, count);
        }
        self.only_changes.2
    }

    /// Forgets the pages in a log.
    fn forget(&mut self, log: usize) {
        self.pages.retain(|_, versions| {
            versions.retain(|version| version.log != log);
            !versions.is_empty()
        });
        if self.only_changes.0 == log {
            self.only_changes = NOT_COUNTED;
        }
    }

    /// The number of the last commit.
    pub fn last_commit(&self) -> u64 {
        self.state.last_commit
    }

    /// Whether there are no commits in the logs.
    pub fn is_empty(&self) -> bool {
        !self.state.logs.iter().any(LogState::has_commits)
    }

    /// Whether the log that commits go to has grown by more than `limit` bytes since it was
    /// started. What it was started with doesn't count, because that would come back in
    /// the next log. With a limit of 0, it is whether the log has any commits.
    pub fn is_full(&self, limit: u64) -> bool {
        let log = &self.state.logs[self.state.current];
        let started = match limit {
            0 => 0,
            _ => self.carried[self.state.current],
        };
        log.has_commits() && log.length.saturating_sub(started) > limit
    }

    /// The newest version of a page that isn't newer than `commit`, if that is in a log.
    pub fn find(&self, no: PageNo, commit: u64) -> Option<Version> {
        let versions = self.pages.get(&no)?;
        let mut newer = versions.iter().rev();
        newer.find(|version| version.commit <= commit).copied()
    }

    /// The commit that wrote a page as it was after `commit`, or 0 if that is
    /// in the main file.
    pub fn version(&self, no: PageNo, commit: u64) -> u64 {
        self.find(no, commit).map_or(0, |version| version.commit)
    }

    /// Whether the next commit has to write a page as a whole, even if it changes little
    /// of it. That is so if too many commits in a row have written only what they changed
    /// in it, or if the current log has only changes to `limit` pages and this would be
    /// one more. The log after it has to start with all of those, while nobody can commit.
    pub fn needs_page(&mut self, no: PageNo, limit: usize) -> bool {
        let full = self.count_only_changes() >= limit;
        let current = self.state.current;
        let versions = self.pages.get(&no).map_or(&[][..], |versions| versions);
        let changes = versions.iter().rev();
        changes.take_while(|version| version.is_changes()).count() >= CHAIN
            || (full && newest(versions, current).is_none())
    }

    /// Reads a page as it was after `commit`, if a log has it as a whole.
    pub fn read(
        &self,
        disk: &mut dyn Disk,
        no: PageNo,
        commit: u64,
        page: &mut Page,
    ) -> io::Result<Place> {
        match self.find(no, commit) {
            None => Ok(Place::Main),
            // The header is never written as changes.
            Some(version) if version.is_changes() => Ok(Place::Gone(version.log)),
            Some(version) => self.read_version(disk, no, &version, page),
        }
    }

    /// Reads what a log has of a version of a page: the page, or the changes to it, which
    /// then take the first bytes of `page`.
    pub fn read_version(
        &self,
        disk: &mut dyn Disk,
        no: PageNo,
        version: &Version,
        page: &mut Page,
    ) -> io::Result<Place> {
        let log = &self.state.logs[version.log];
        let length = version.changes.map_or(PAGE_SIZE, |length| length as usize);
        let mut bytes = vec![0; FRAME_HEADER + length];
        let file = LOGS[version.log];
        match disk.read(file, version.offset - FRAME_HEADER as u64, &mut bytes) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {}
            result => {
                result?;
                let intact = decode_frame(&bytes).is_some_and(|frame| {
                    (frame.generation, frame.commit, frame.page_no, frame.changes)
                        == (log.generation, version.commit, no, version.changes)
                });
                if intact {
                    page[..length].copy_from_slice(&bytes[FRAME_HEADER..]);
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

    /// The pages that are copied from a log to the main file, in order, each with its
    /// newest version there. Those that the log only has changes to aren't among them: the
    /// other log was started with them.
    pub fn copied(&self, log: usize) -> Vec<(PageNo, u64)> {
        let pages = self.pages.iter();
        let mut pages: Vec<_> = pages
            .filter_map(|(&no, versions)| match newest(versions, log)? {
                (version, true) => Some((no, version.commit)),
                (_, false) => None,
            })
            .collect();
        pages.sort_unstable();
        pages
    }

    /// The pages that the current log can't make on its own, because it only has changes
    /// to them, in order. The next log has to start with them.
    pub fn to_carry(&self) -> Vec<PageNo> {
        let current = self.state.current;
        let pages = self.pages.iter();
        let mut pages: Vec<_> = pages
            .filter(|(_, versions)| only_changes(versions, current))
            .map(|(&no, _)| no)
            .collect();
        pages.sort_unstable();
        pages
    }

    /// Whether the newer log has every page that the older one can't make on its own. It
    /// was started with them, unless a file has been tampered with.
    pub fn is_carried(&self, older: usize) -> bool {
        self.pages.values().all(|versions| {
            !matches!(newest(versions, older), Some((_, false)))
                || versions.last().is_some_and(|last| last.log != older)
        })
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
        let other = self.clear_unused(disk)?;
        self.publish(disk, |state| {
            state.logs[index] = log;
            state.logs[1 - index] = other;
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
        if log.status != LogStatus::InUse {
            return Ok(());
        }
        let offset = self.state.synced_length.max(HEADER as u64);
        let mut reader = Reader::new(file, offset, log.length);
        while reader.offset() < log.length {
            let offset = reader.offset();
            let frame = match reader.next(disk) {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => None,
                result => result
                    .map_err(unchanged)?
                    .filter(|(frame, _)| frame.generation == log.generation),
            };
            let Some((_, bytes)) = frame else {
                // After a failed sync, some systems go back to what the disk
                // has.
                return Err(AppendError {
                    error: io::Error::other(damaged(disk, file)),
                    outcome: Outcome::Unusable,
                });
            };
            disk.write(file, offset, bytes).map_err(unchanged)?;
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

    /// Begins to make commits go to the other log, which must have been copied. Needs
    /// the locks for syncing and for commits. If a sync fails, the logs can't
    /// be used any more.
    ///
    /// `pages` is how many [`Wal::to_carry`] returns. They have to be passed to
    /// [`Wal::carry`], in the same order, and then [`Wal::end_switch`] does the rest. If
    /// any of this fails, or is interrupted, commits go on in the log that they went to.
    pub fn begin_switch(
        &mut self,
        disk: &mut dyn Disk,
        pages: usize,
    ) -> std::result::Result<Switch, AppendError> {
        // Whoever finds a commit in the next log relies on all in this one.
        if self.state.syncing || self.state.synced < self.state.last_commit {
            self.sync_all(disk)?;
        }
        let next = 1 - self.state.current;
        let mut log = self.state.logs[next];
        if pages > 0 {
            // If this is interrupted, whoever commits next finds out, and sees to it that
            // what has been written to the next log by then is removed before it is used.
            self.publish(disk, |state| state.busy = true)
                .map_err(unchanged)?;
        }
        if log.status == LogStatus::Retired {
            // The current log can be copied from now on. By then, the older
            // commits in this one must be gone for good, because they wouldn't
            // fit the main file any more.
            empty(disk, LOGS[next], &mut log)?;
        }
        let mut state = self.state;
        state.logs[next] = log;
        state.current = next;
        state.synced_length = 0;
        state.busy = false;
        Ok(Switch {
            state,
            left: pages,
            offset: 0,
            pages: Vec::new(),
        })
    }

    /// Writes some of the pages that the new log starts with.
    pub fn carry(
        &mut self,
        disk: &mut dyn Disk,
        switch: &mut Switch,
        pages: &[(PageNo, &Page)],
    ) -> std::result::Result<(), AppendError> {
        debug_assert!(!pages.is_empty() && pages.len() <= switch.left);
        let length = (pages.len() * FRAME) as u64;
        let state = &mut switch.state;
        if switch.pages.is_empty() {
            switch.offset = start_log(disk, state, length)?;
        }
        let log = &mut state.logs[state.current];
        let end = switch.offset + length;
        if end > log.file_length && disk.waits() {
            grow(disk, LOGS[state.current], log, end);
        }
        let mut bytes = Vec::with_capacity(length as usize);
        for &(page_no, page) in pages {
            switch.left -= 1;
            let frame = Frame {
                page_no,
                last: switch.left == 0,
                carried: true,
                changes: None,
                commit: state.last_commit + 1,
                generation: log.generation,
                synced: state.synced,
            };
            let at = switch.offset + (bytes.len() + FRAME_HEADER) as u64;
            switch.pages.push((page_no, at));
            encode_frame(&mut bytes, &frame, &Written::Page(page, None));
        }
        disk.write(LOGS[state.current], switch.offset, &bytes)
            .map_err(unchanged)?;
        switch.offset = end;
        log.file_length = log.file_length.max(end);
        Ok(())
    }

    /// Makes commits go to the other log, and tells the other sessions.
    pub fn end_switch(
        &mut self,
        disk: &mut dyn Disk,
        switch: Switch,
    ) -> std::result::Result<(), AppendError> {
        debug_assert!(switch.left == 0);
        let mut state = switch.state;
        let current = state.current;
        if !switch.pages.is_empty() {
            let commit = state.last_commit + 1;
            state.logs[current].last_commit = commit;
            state.logs[current].length = switch.offset;
            state.last_commit = commit;
            // Every snapshot that is taken while commits go to this log has to have these
            // pages, so they can't wait for a sync as other commits do.
            disk.sync(LOGS[current]).map_err(|error| AppendError {
                error,
                outcome: Outcome::Unusable,
            })?;
            state.all_synced();
        }
        self.publish(disk, |published| {
            *published = State {
                sequence: published.sequence,
                ..state
            }
        })
        .map_err(unchanged)?;
        if !switch.pages.is_empty() {
            self.read[current] = (state.logs[current].generation, switch.offset);
            self.carried[current] = switch.offset;
        }
        for (no, offset) in switch.pages {
            let version = Version {
                commit: state.last_commit,
                log: current,
                offset,
                changes: None,
            };
            self.add_version(no, version);
        }
        Ok(())
    }

    /// Gives up a change of the log that commits go to, after a failure.
    pub fn abandon_switch(&mut self, disk: &mut dyn Disk) {
        // If this fails, the next session to commit finds the log busy, and cleans up.
        if let Ok(log) = self.clear_unused(disk) {
            let next = 1 - self.state.current;
            let _ = self.publish(disk, |state| {
                state.logs[next] = log;
                state.busy = false;
            });
        }
    }

    /// Removes what a change of logs that was given up or interrupted has left in the log
    /// that commits don't go to, if that has no commits, and returns its new state.
    ///
    /// This has to be done before the next commit. Otherwise the two logs wouldn't fit
    /// together after a power failure: the one would start after a commit that is no
    /// longer the other's last.
    fn clear_unused(&self, disk: &mut dyn Disk) -> std::result::Result<LogState, AppendError> {
        let index = 1 - self.state.current;
        let file = LOGS[index];
        let mut log = self.state.logs[index];
        if log.status == LogStatus::InUse || !disk.exists(file) {
            return Ok(log);
        }
        if log.status == LogStatus::Retired {
            // The change of logs emptied it, and may have started it again. Then it no
            // longer has the log that the state knows.
            let length = disk.length(file).map_err(unchanged)?;
            let header = read_header(disk, file, length);
            let header = header.map_err(|e| unchanged(io::Error::other(e)))?;
            let same = header.is_some_and(|header| header.generation == log.generation);
            if !same && length > 0 {
                let mut emptied = log;
                empty(disk, file, &mut emptied)?;
            }
        } else if log.status == LogStatus::Absent {
            // It was created for the change of logs, or else by some other program.
            read_log(disk, file).map_err(|e| unchanged(io::Error::other(e)))?;
            log = LogState::default();
            empty(disk, file, &mut log)?;
        } else if disk.length(file).map_err(unchanged)? > 0 {
            empty(disk, file, &mut log)?;
        }
        Ok(log)
    }

    /// Adds a commit that writes `pages`, of which there must be at least
    /// one, and tells the other sessions. It still has to be synced. Needs the
    /// lock for commits. `header` is the database's new one.
    ///
    /// If this fails, the log may be left busy, and has to be cleaned up.
    pub fn append(
        &mut self,
        disk: &mut dyn Disk,
        pages: &[(PageNo, Written)],
        header: MainHeader,
    ) -> std::result::Result<(), AppendError> {
        let mut state = self.state;
        let busy = self.publish(disk, |published| {
            published.busy = true;
        });
        busy.map_err(unchanged)?;

        let result = write_commit(disk, &mut state, pages);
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
        let mut offset = log.length - length_of(pages);
        self.read[state.current] = (log.generation, log.length);
        for (no, written) in pages {
            let changes = match written {
                Written::Page(..) => None,
                Written::Changes(changes) => Some(changes.len() as u32),
            };
            let version = Version {
                commit: state.last_commit,
                log: state.current,
                offset: offset + FRAME_HEADER as u64,
                changes,
            };
            self.add_version(*no, version);
            offset += (FRAME_HEADER + changes.map_or(PAGE_SIZE, |length| length as usize)) as u64;
        }
        Ok(())
    }
}

/// The newest version of a page in a log, if it has one, and whether the log can make
/// it on its own: from a page that it has, and the changes to it that follow.
/// Whether a log only has changes to the page with these versions, and not the page.
fn only_changes(versions: &[Version], log: usize) -> bool {
    matches!(newest(versions, log), Some((_, false)))
}

fn newest(versions: &[Version], log: usize) -> Option<(Version, bool)> {
    let at = versions.iter().rposition(|version| version.log == log)?;
    let own = versions[..=at].iter().rev();
    let mut own = own.take_while(|version| version.log == log);
    Some((versions[at], own.any(|version| !version.is_changes())))
}

/// How many bytes a commit takes in a log.
fn length_of(pages: &[(PageNo, Written)]) -> u64 {
    let lengths = pages.iter().map(|(_, written)| match written {
        Written::Page(..) => FRAME,
        Written::Changes(changes) => FRAME_HEADER + changes.len(),
    });
    lengths.sum::<usize>() as u64
}

fn unchanged(error: io::Error) -> AppendError {
    AppendError {
        error,
        outcome: Outcome::Unchanged,
    }
}

/// Gets the current log ready for a commit of `length` bytes: starts it if it has no
/// commits of its own yet, and makes its file longer. Keeps `state` up to date. Returns
/// where the commit goes.
fn start_log(
    disk: &mut dyn Disk,
    state: &mut State,
    length: u64,
) -> std::result::Result<u64, AppendError> {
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
    let end = start + length;
    // Only a sync is faster for it.
    if end > log.file_length && disk.waits() {
        grow(disk, file, log, end);
    }

    if !started {
        let header = Header {
            version: VERSION,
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
    Ok(start)
}

/// Writes a commit to the current log. Starts the log if it has none of its own
/// yet. Keeps `state` up to date.
fn write_commit(
    disk: &mut dyn Disk,
    state: &mut State,
    pages: &[(PageNo, Written)],
) -> std::result::Result<(), AppendError> {
    let start = start_log(disk, state, length_of(pages))?;
    let end = start + length_of(pages);
    let log = &mut state.logs[state.current];
    let file = LOGS[state.current];

    let commit = state.last_commit + 1;
    // Many frames are written at once, which takes less time than one after the other.
    let mut bytes = Vec::with_capacity((end - start).min((AT_ONCE * FRAME) as u64) as usize);
    let (mut offset, mut frames) = (start, 0);
    for (i, (page_no, written)) in pages.iter().enumerate() {
        let frame = Frame {
            page_no: *page_no,
            last: i + 1 == pages.len(),
            carried: false,
            changes: match written {
                Written::Page(..) => None,
                Written::Changes(changes) => Some(changes.len() as u32),
            },
            commit,
            generation: log.generation,
            synced: state.synced,
        };
        encode_frame(&mut bytes, &frame, written);
        frames += 1;
        if frames == AT_ONCE || frame.last {
            disk.write(file, offset, &bytes).map_err(unchanged)?;
            offset += bytes.len() as u64;
            bytes.clear();
            frames = 0;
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
        carried: 0,
        header,
    };
    // The pages of the commit being read.
    let mut pages = Vec::new();
    let mut synced = 0;
    let mut reader = Reader::new(file, HEADER as u64, file_length);
    loop {
        let offset = reader.offset();
        let frame = reader.next(disk)?;
        let next_commit = contents.last_commit.wrapping_add(1);
        let frame = frame.filter(|(frame, _)| {
            frame.generation == contents.header.generation && frame.commit == next_commit
        });
        // Where the first frame that isn't valid or in its place is, the log ends. Without
        // it, there is no telling where the next one would start.
        let Some((frame, _)) = frame else {
            break;
        };
        // Nothing of that version wrote these.
        if contents.header.version == PAGES_ONLY && (frame.carried || frame.changes.is_some()) {
            return Err(damaged(disk, file));
        }
        synced = synced.max(frame.synced);
        let version = Version {
            commit: next_commit,
            log: 0,
            offset: offset + FRAME_HEADER as u64,
            changes: frame.changes,
        };
        pages.push((frame.page_no, version));
        if frame.last {
            contents.pages.append(&mut pages);
            contents.last_commit = next_commit;
            contents.length = reader.offset();
            if frame.carried {
                contents.carried = contents.length;
            }
        }
    }
    // The frames after that are of no use, but they say what had been synced.
    let generation = contents.header.generation;
    synced = synced.max(synced_later(
        disk,
        file,
        reader.offset(),
        file_length,
        generation,
    )?);
    // A commit that isn't complete may have been interrupted, but not if it
    // is known to have been synced. Then it has been damaged since.
    if contents.last_commit < synced {
        return Err(damaged(disk, file));
    }
    Ok(Some(contents))
}

/// The newest commit that a valid frame of a log says had been synced, among those that
/// start at `offset` or later. They can start anywhere, because the frames before them
/// aren't valid, and so don't tell where they end.
fn synced_later(
    disk: &mut dyn Disk,
    file: FileId,
    mut offset: u64,
    end: u64,
    generation: u64,
) -> Result<u64> {
    const STEP: usize = 64 * 1024;
    let mut synced = 0;
    let mut bytes = Vec::new();
    while offset + FRAME_HEADER as u64 <= end {
        // So much that every frame that starts in the first part is there as a whole.
        let length = (end - offset).min((STEP + FRAME) as u64) as usize;
        bytes.resize(length, 0);
        disk.read(file, offset, &mut bytes)?;
        for at in 0..(length - FRAME_HEADER + 1).min(STEP) {
            // Most of what is there is zeros, which this tells from a frame at once.
            if read_u64(&bytes, at + 16) != generation {
                continue;
            }
            let frame = decode_header(&bytes[at..]).and_then(|frame| {
                let frame_end = at + FRAME_HEADER + frame.length();
                decode_frame(bytes.get(at..frame_end)?)
            });
            synced = synced.max(frame.map_or(0, |frame| frame.synced));
        }
        offset += STEP as u64;
    }
    Ok(synced)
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
    let version = read_u32(&bytes, 8);
    if length < HEADER
        || bytes[..8] != *MAGIC
        || !(PAGES_ONLY..=VERSION).contains(&version)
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
        version,
        base: read_u64(&bytes, 16),
        generation: read_u64(&bytes, 24),
        start: read_u64(&bytes, 32),
    }))
}

fn encode_header(header: &Header) -> [u8; HEADER] {
    let mut bytes = [0; HEADER];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..12].copy_from_slice(&header.version.to_le_bytes());
    bytes[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
    bytes[16..24].copy_from_slice(&header.base.to_le_bytes());
    bytes[24..32].copy_from_slice(&header.generation.to_le_bytes());
    bytes[32..40].copy_from_slice(&header.start.to_le_bytes());
    let checksum = crc32c(&[&bytes[..40]]);
    bytes[40..].copy_from_slice(&checksum.to_le_bytes());
    bytes
}

/// Appends a frame to `bytes`.
fn encode_frame(bytes: &mut Vec<u8>, frame: &Frame, written: &Written) {
    static PAGE: Zeros = Zeros::new(PAGE_SIZE);
    let start = bytes.len();
    let flags = (u32::from(frame.last) * LAST)
        | (u32::from(frame.carried) * CARRIED)
        | frame.changes.map_or(0, |length| CHANGES | length << 8);
    bytes.extend_from_slice(&frame.page_no.to_le_bytes());
    bytes.extend_from_slice(&flags.to_le_bytes());
    bytes.extend_from_slice(&frame.commit.to_le_bytes());
    bytes.extend_from_slice(&frame.generation.to_le_bytes());
    bytes.extend_from_slice(&frame.synced.to_le_bytes());
    let header = &bytes[start..];
    let checksum = match written {
        Written::Page(page, raw) => {
            let raw = raw.unwrap_or_else(|| checksum::raw(&page[..]));
            checksum::joined(&[header], raw, &PAGE)
        }
        Written::Changes(changes) => crc32c(&[header, changes]),
    };
    bytes.extend_from_slice(&checksum.to_le_bytes());
    match written {
        Written::Page(page, _) => bytes.extend_from_slice(&page[..]),
        Written::Changes(changes) => bytes.extend_from_slice(changes),
    }
}

/// Reads a frame's header, or `None` if the frame isn't valid. `bytes` is a
/// whole frame.
fn decode_frame(bytes: &[u8]) -> Option<Frame> {
    let frame = decode_header(bytes)?;
    let intact = bytes.len() == FRAME_HEADER + frame.length()
        && read_u32(bytes, FRAME_HEADER - 4) == frame_checksum(bytes);
    intact.then_some(frame)
}

/// Reads a frame's header without its checksum, or `None` if it can't be one. `bytes`
/// starts with the header.
fn decode_header(bytes: &[u8]) -> Option<Frame> {
    let flags = read_u32(bytes, 4);
    let changes = match flags & !(LAST | CARRIED) {
        0 => None,
        rest if rest & 0xFF == CHANGES && (rest >> 8) as usize <= delta::MAX => Some(rest >> 8),
        _ => return None,
    };
    Some(Frame {
        page_no: read_u32(bytes, 0),
        last: flags & LAST != 0,
        carried: flags & CARRIED != 0,
        changes,
        commit: read_u64(bytes, 8),
        generation: read_u64(bytes, 16),
        synced: read_u64(bytes, 24),
    })
}

/// The checksum of a frame. It covers the header before it and what follows it.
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
