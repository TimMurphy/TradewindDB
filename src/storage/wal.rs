//! The write-ahead log.
//!
//! A commit appends its changed pages to the log and syncs it. Once that is
//! done, the changes are durable. The main file is only updated later, by a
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
//! Version 1 of the format has no number in the log's header, and no synced
//! commit in a frame's, because it was always the one before. Such a log is
//! still read, but not added to.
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
use std::io;

use super::checksum::crc32c;
use super::disk::{Disk, FileId, LOGS};
use super::pager::{PAGE_SIZE, Page, PageNo, random};
use crate::error::{Error, Result};

const MAGIC: &[u8; 8] = b"TRADEWAL";
const VERSION: u32 = 2;
const HEADER: usize = 44;
const FRAME_HEADER: usize = 36;
const FRAME: usize = FRAME_HEADER + PAGE_SIZE;

/// The sizes of the log's header and of a frame's in a version of the format.
/// Both end with a checksum.
fn header_sizes(version: u32) -> (usize, usize) {
    match version {
        1 => (36, 28),
        _ => (HEADER, FRAME_HEADER),
    }
}

/// The least and the most to make the log longer by at a time.
const MIN_GROWTH: u64 = 8 * FRAME as u64;
const MAX_GROWTH: u64 = 1024 * 1024;

pub struct Wal {
    /// What the next log to be started builds on: the main file's id, or the
    /// generation of the log that will have been copied to it by then.
    next_base: u64,
    /// The number of the last commit.
    last_commit: u64,
    /// In the order of [`LOGS`].
    logs: [Log; 2],
    /// The index of the log that commits go to.
    current: usize,
    /// Where the versions of each page are, oldest first.
    pages: HashMap<PageNo, Vec<Version>>,
    /// Whether the main file has been synced since the database was opened.
    main_synced: bool,
}

#[derive(Default)]
struct Log {
    /// The version of its format.
    version: u32,
    generation: u64,
    /// The number of its last commit, if it has any.
    last_commit: u64,
    /// The length of the part that holds commits. 0 if there is no header.
    length: u64,
    /// The length of the file, including the zeros at the end.
    file_length: u64,
    /// Whether the directory has been synced since the file was created or
    /// the database was opened.
    entry_synced: bool,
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

/// A log that commits no longer go to, and that is to be copied.
#[derive(Clone, Copy)]
pub struct Older {
    pub last_commit: u64,
    /// The id for the main file to have once it has been copied.
    pub generation: u64,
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
    /// Empty logs for the main file with this id.
    pub fn new(id: u64) -> Wal {
        Wal {
            next_base: id,
            last_commit: 0,
            logs: Default::default(),
            current: 0,
            pages: HashMap::new(),
            main_synced: false,
        }
    }

    /// Reads the commits in a database's logs, if it has any. `id` is `None`
    /// for a new database, whose logs can't have any.
    pub fn open(disk: &mut dyn Disk, id: Option<u64>) -> Result<Wal> {
        // Both are checked before either is changed.
        let found = [read_log(disk, FileId::Log)?, read_log(disk, FileId::Log2)?];
        let order = check_order(disk, &found, id)?;

        let mut wal = Wal::new(id.unwrap_or(0));
        for (index, file) in LOGS.into_iter().enumerate() {
            if !disk.exists(file) {
                continue;
            }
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
            wal.logs[index] = Log {
                version: contents.header.version,
                generation: contents.header.generation,
                last_commit: contents.last_commit,
                length: contents.length,
                file_length: contents.length,
                entry_synced: false,
            };
            for &(no, commit, offset) in &contents.pages {
                wal.add_version(no, commit, index, offset);
            }
            wal.last_commit = contents.last_commit;
            wal.current = index;
        }
        Ok(wal)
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

    /// The number of the last commit.
    pub fn last_commit(&self) -> u64 {
        self.last_commit
    }

    /// Whether there are no commits in the logs.
    pub fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// The size in bytes of the log that commits go to, or 0 if it has none.
    pub fn length(&self) -> u64 {
        match self.logs[self.current].length {
            length if length > HEADER as u64 => length,
            _ => 0,
        }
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
    ) -> io::Result<bool> {
        let Some(version) = self.find(no, commit) else {
            return Ok(false);
        };
        disk.read(LOGS[version.log], version.offset, page)?;
        Ok(true)
    }

    /// The log that has to be copied to the main file, if there is one.
    pub fn older(&self) -> Option<Older> {
        let log = &self.logs[1 - self.current];
        (log.length > 0).then_some(Older {
            last_commit: log.last_commit,
            generation: log.generation,
        })
    }

    /// The pages in the older log, in order, each with its newest version
    /// there.
    pub fn older_pages(&self) -> Vec<(PageNo, u64)> {
        let older = 1 - self.current;
        let newest = |versions: &[Version]| {
            let mut versions = versions.iter().rev();
            versions.find(|version| version.log == older).copied()
        };
        let pages = self.pages.iter();
        let mut pages: Vec<_> = pages
            .filter_map(|(&no, versions)| Some((no, newest(versions)?.commit)))
            .collect();
        pages.sort_unstable();
        pages
    }

    /// Makes commits go to the other log, which must be empty, while this one
    /// must have some. The other log is started by the next commit.
    pub fn switch(&mut self) {
        debug_assert!(self.older().is_none() && self.length() > 0);
        self.next_base = self.logs[self.current].generation;
        self.current = 1 - self.current;
    }

    /// Adds a commit that writes `pages`, of which there must be at least
    /// one, and waits until it is on disk.
    pub fn append(
        &mut self,
        disk: &mut dyn Disk,
        pages: &[(PageNo, &Page)],
    ) -> std::result::Result<(), AppendError> {
        // After a failed sync, there is no telling what is on the disk.
        let sync_failed = |error| AppendError {
            error,
            outcome: Outcome::Unusable,
        };
        // Opening a database switches away from any log that it finds, so one
        // in an old format never gets here.
        let current = &self.logs[self.current];
        debug_assert!(current.length == 0 || current.version == VERSION);
        let file = LOGS[self.current];
        if !disk.exists(file) {
            disk.create_log(file).map_err(|error| AppendError {
                error,
                outcome: Outcome::Unchanged,
            })?;
            self.logs[self.current].entry_synced = false;
        }
        if !self.main_synced {
            // What the log builds on has to be durable. If the last user of
            // the database was killed, it may not have got round to syncing
            // what it wrote.
            disk.sync(FileId::Main).map_err(sync_failed)?;
            self.main_synced = true;
        }
        let commit = self.last_commit + 1;
        let log = &mut self.logs[self.current];
        if !log.entry_synced {
            // So does the log's directory entry.
            disk.sync_directory().map_err(sync_failed)?;
            log.entry_synced = true;
        }
        let start = log.length.max(HEADER as u64);
        let end = start + (pages.len() * FRAME) as u64;
        if end > log.file_length {
            log.grow(disk, file, end);
        }

        if log.length == 0 {
            let header = Header {
                version: VERSION,
                base: self.next_base,
                generation: random(),
                start: self.last_commit,
            };
            if let Err(error) = disk.write(file, 0, &encode_header(&header)) {
                return Err(log.trim(disk, file, error));
            }
            disk.sync(file).map_err(sync_failed)?;
            log.version = VERSION;
            log.generation = header.generation;
            log.last_commit = self.last_commit;
            log.length = HEADER as u64;
        }

        let mut write = || {
            for (i, &(page_no, page)) in pages.iter().enumerate() {
                let frame = Frame {
                    page_no,
                    last: i + 1 == pages.len(),
                    commit,
                    generation: log.generation,
                    synced: self.last_commit,
                };
                let offset = start + (i * FRAME) as u64;
                disk.write(file, offset, &encode_frame(&frame, page))?;
            }
            Ok(())
        };
        if let Err(error) = write() {
            return Err(log.trim(disk, file, error));
        }
        disk.sync(file).map_err(|error| AppendError {
            error,
            outcome: Outcome::Unknown,
        })?;

        log.last_commit = commit;
        log.length = end;
        // It is longer than `grow` left it if that failed. The next call must
        // not write its zeros over this commit.
        log.file_length = log.file_length.max(end);
        self.last_commit = commit;
        for (i, (no, _)) in pages.iter().enumerate() {
            let offset = start + (i * FRAME + FRAME_HEADER) as u64;
            self.add_version(*no, commit, self.current, offset);
        }
        Ok(())
    }

    /// Empties the older log, once all its pages are safely in the main file.
    /// If this fails and leaves the log empty, the logs can't be used any more.
    pub fn reset_older(&mut self, disk: &mut dyn Disk) -> io::Result<()> {
        let older = 1 - self.current;
        disk.truncate(LOGS[older], 0)?;
        self.logs[older].length = 0;
        self.logs[older].file_length = 0;
        self.pages.retain(|_, versions| {
            versions.retain(|version| version.log != older);
            !versions.is_empty()
        });
        // Without this, a crash during a later commit could leave some of its
        // frames among the old ones, which would look like damage. And the
        // other log must not be copied while this one can come back.
        disk.sync(LOGS[older])
    }
}

impl Log {
    /// Removes what a failed write left at the end of the log.
    fn trim(&mut self, disk: &mut dyn Disk, file: FileId, error: io::Error) -> AppendError {
        // Without the sync, these frames could turn up among those of the
        // next commit after a crash, and pass for part of it.
        let trimmed = disk
            .truncate(file, self.length)
            .and_then(|()| disk.sync(file));
        self.file_length = self.length;
        let outcome = match trimmed {
            Ok(()) => Outcome::Unchanged,
            Err(_) => Outcome::Unusable,
        };
        AppendError { error, outcome }
    }

    /// Makes the file longer than `end`, by more the longer it already is.
    fn grow(&mut self, disk: &mut dyn Disk, file: FileId, end: u64) {
        let target = end + end.clamp(MIN_GROWTH, MAX_GROWTH);
        let zeros = vec![0; (target - self.file_length) as usize];
        // If there is no space for this, there may still be for the commit.
        if disk.write(file, self.file_length, &zeros).is_ok() {
            self.file_length = target;
        }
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
    let (header_size, frame_header) = header_sizes(header.version);
    let mut contents = Contents {
        last_commit: header.start,
        length: header_size as u64,
        pages: Vec::new(),
        header,
    };
    // The pages of the commit being read.
    let mut pages = Vec::new();
    // Whether every frame so far has been valid and in its place.
    let mut intact = true;
    let mut synced = 0;
    let mut offset = header_size as u64;
    let mut bytes = vec![0; frame_header + PAGE_SIZE];
    while offset + bytes.len() as u64 <= file_length {
        disk.read(file, offset, &mut bytes)?;
        let frame = decode_frame(contents.header.version, &bytes)
            .filter(|frame| frame.generation == contents.header.generation);
        let next_commit = contents.last_commit.wrapping_add(1);
        intact &= frame.as_ref().is_some_and(|f| f.commit == next_commit);
        if let Some(frame) = frame {
            synced = synced.max(frame.synced);
            if intact {
                pages.push((frame.page_no, next_commit, offset + frame_header as u64));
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

fn damaged(disk: &dyn Disk, file: FileId) -> Error {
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
         if it is another program's, move it away or rename the database",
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
    let version = read_u32(&bytes, 8);
    let (size, _) = header_sizes(version);
    let end = size - 4;
    if length < size
        || bytes[..8] != *MAGIC
        || !(1..=VERSION).contains(&version)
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
        start: if version == 1 {
            0
        } else {
            read_u64(&bytes, 32)
        },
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

fn encode_frame(frame: &Frame, page: &Page) -> [u8; FRAME] {
    let mut bytes = [0; FRAME];
    bytes[..4].copy_from_slice(&frame.page_no.to_le_bytes());
    bytes[4..8].copy_from_slice(&u32::from(frame.last).to_le_bytes());
    bytes[8..16].copy_from_slice(&frame.commit.to_le_bytes());
    bytes[16..24].copy_from_slice(&frame.generation.to_le_bytes());
    bytes[24..32].copy_from_slice(&frame.synced.to_le_bytes());
    bytes[FRAME_HEADER..].copy_from_slice(page);
    let checksum = frame_checksum(FRAME_HEADER, &bytes);
    bytes[FRAME_HEADER - 4..FRAME_HEADER].copy_from_slice(&checksum.to_le_bytes());
    bytes
}

/// Reads a frame's header, or `None` if the frame isn't valid. `bytes` is a
/// whole frame in this version of the format.
fn decode_frame(version: u32, bytes: &[u8]) -> Option<Frame> {
    let (_, size) = header_sizes(version);
    if read_u32(bytes, size - 4) != frame_checksum(size, bytes) {
        return None;
    }
    let commit = read_u64(bytes, 8);
    Some(Frame {
        page_no: read_u32(bytes, 0),
        last: read_u32(bytes, 4) == 1,
        commit,
        generation: read_u64(bytes, 16),
        synced: if version == 1 {
            commit.saturating_sub(1)
        } else {
            read_u64(bytes, 24)
        },
    })
}

/// The checksum of a frame with a header of this size. It covers the header
/// before it and the page.
fn frame_checksum(header: usize, bytes: &[u8]) -> u32 {
    crc32c(&[&bytes[..header - 4], &bytes[header..]])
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
