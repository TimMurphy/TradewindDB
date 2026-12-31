//! The write-ahead log.
//!
//! A commit appends its changed pages to the log and syncs it. Once that is
//! done, the changes are durable. The main file is only updated later, by a
//! checkpoint, which can be repeated from the log if it is interrupted.
//!
//! The log starts with a header: magic bytes, the format version and page
//! size as `u32`s, the main file's id and the log's generation as `u64`s, and
//! a `u32` checksum of all that.
//!
//! The id is that of the version of the main file that the log builds on. A
//! checkpoint changes it to the log's generation. A log therefore fits a main
//! file with either: with the second, a checkpoint had at least begun. It
//! doesn't fit any other version, such as an older copy put back from a
//! backup, which would be ruined by adding some newer pages to it.
//!
//! Frames follow, one for each page written. A frame is a header, then the
//! page. Its header has the page number and a `u32` that is 1 in the last
//! frame of a commit and otherwise 0, then the commit's number and the log's
//! generation as `u64`s, then a `u32` checksum of the frame.
//!
//! The header is synced before any frame is written. A file without a valid
//! header therefore either has no commits, and nothing else in it, or it is
//! damaged or not a log.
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
use super::disk::{Disk, FileId};
use super::pager::{PAGE_SIZE, Page, PageNo, random};
use crate::error::{Error, Result};

const MAGIC: &[u8; 8] = b"TRADEWAL";
const VERSION: u32 = 1;
const HEADER: usize = 36;
const FRAME_HEADER: usize = 28;
const FRAME: usize = FRAME_HEADER + PAGE_SIZE;
/// Where a frame's checksum is. It covers the header before it and the page.
const FRAME_CHECKSUM: usize = 24;

/// The least and the most to make the log longer by at a time.
const MIN_GROWTH: u64 = 8 * FRAME as u64;
const MAX_GROWTH: u64 = 1024 * 1024;

pub struct Wal {
    /// The main file's id as of the last complete checkpoint.
    id: u64,
    generation: u64,
    /// The number of the last commit in the log.
    last_commit: u64,
    /// The length of the part that holds commits. 0 if there is no header.
    length: u64,
    /// The length of the file, including the zeros at the end.
    file_length: u64,
    /// Where in the log the newest version of each page starts.
    pages: HashMap<PageNo, u64>,
    /// Whether the main file and the directory have been synced since the
    /// database was opened.
    settled: bool,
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

struct Frame {
    page_no: PageNo,
    last: bool,
    commit: u64,
    generation: u64,
}

impl Wal {
    /// An empty log for the main file with this id.
    pub fn new(id: u64) -> Wal {
        Wal {
            id,
            generation: 0,
            last_commit: 0,
            length: 0,
            file_length: 0,
            pages: HashMap::new(),
            settled: false,
        }
    }

    /// Reads the commits in a database's log, if it has one. `id` is `None`
    /// for a new database, whose log can't have any.
    pub fn open(disk: &mut dyn Disk, id: Option<u64>) -> Result<Wal> {
        let mut wal = Wal::new(id.unwrap_or(0));
        let file_length = disk.length(FileId::Log)?;
        if file_length == 0 {
            if disk.log_exists() {
                disk.sync(FileId::Log)?;
            }
            return Ok(wal);
        }
        if let Some((base, generation)) = read_header(disk, file_length)? {
            wal.generation = generation;
            wal.length = HEADER as u64;
            wal.scan(disk, file_length)?;
            if wal.last_commit > 0 && ![Some(base), Some(generation)].contains(&id) {
                return Err(Error::corrupt(format!(
                    "the log {} belongs to another database, or to another version of this one, \
                     such as the one before a backup was restored; move it away if it isn't needed",
                    disk.log_name()
                )));
            }
        } else {
            check_is_blank(disk, file_length)?;
        }
        // Remove an unfinished commit, or a log that never got to its first.
        if wal.last_commit == 0 {
            wal.length = 0;
        }
        if wal.length < file_length {
            disk.truncate(FileId::Log, wal.length)?;
        }
        // The commits may only be in the system's memory, if the last program
        // was killed before its sync, or if that failed. A checkpoint is about
        // to rely on them. They are written again because after a failed sync,
        // the system may consider them written, and not try any more.
        rewrite(disk, wal.length)?;
        // For the trimming, this matters for the same reason as in `append`.
        disk.sync(FileId::Log)?;
        wal.file_length = wal.length;
        Ok(wal)
    }

    /// Finds the complete commits at the start of the log.
    fn scan(&mut self, disk: &mut dyn Disk, file_length: u64) -> Result<()> {
        // The pages of the commit being read.
        let mut pages = Vec::new();
        // Whether every frame so far has been valid and in its place.
        let mut intact = true;
        let mut offset = HEADER as u64;
        while offset + FRAME as u64 <= file_length {
            let mut bytes = [0; FRAME];
            disk.read(FileId::Log, offset, &mut bytes)?;
            let frame = decode_frame(&bytes).filter(|frame| frame.generation == self.generation);
            let next_commit = self.last_commit + 1;
            match frame {
                Some(frame) if intact && frame.commit == next_commit => {
                    pages.push((frame.page_no, offset + FRAME_HEADER as u64));
                    if frame.last {
                        self.pages.extend(pages.drain(..));
                        self.last_commit = next_commit;
                        self.length = offset + FRAME as u64;
                    }
                }
                // A commit is synced before the next one starts, so only the
                // last can be unfinished. If a later one follows, this one
                // was finished and has been damaged since.
                Some(frame) if frame.commit > next_commit => {
                    return Err(Error::corrupt(format!(
                        "the log {} is damaged",
                        disk.log_name()
                    )));
                }
                _ => intact = false,
            }
            offset += FRAME as u64;
        }
        Ok(())
    }

    /// The id for the main file to have once a checkpoint is complete.
    pub fn next_id(&self) -> u64 {
        self.generation
    }

    /// Whether there are no commits in the log.
    pub fn is_empty(&self) -> bool {
        self.last_commit == 0
    }

    /// The size of the log in bytes.
    pub fn length(&self) -> u64 {
        self.length
    }

    /// Reads the newest version of a page, if it is in the log.
    pub fn read(&self, disk: &mut dyn Disk, no: PageNo, page: &mut Page) -> io::Result<bool> {
        let Some(&offset) = self.pages.get(&no) else {
            return Ok(false);
        };
        disk.read(FileId::Log, offset, page)?;
        Ok(true)
    }

    /// The numbers of the pages in the log, in order.
    pub fn page_numbers(&self) -> Vec<PageNo> {
        let mut numbers: Vec<_> = self.pages.keys().copied().collect();
        numbers.sort_unstable();
        numbers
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
        if !disk.log_exists() {
            disk.create_log().map_err(|error| AppendError {
                error,
                outcome: Outcome::Unchanged,
            })?;
        }
        if !self.settled {
            // The log's directory entry has to be durable, and so does what
            // the log builds on. If the last user of the database was killed,
            // it may not have got round to syncing what it wrote.
            disk.sync(FileId::Main).map_err(sync_failed)?;
            disk.sync_directory().map_err(sync_failed)?;
            self.settled = true;
        }
        let start = self.length.max(HEADER as u64);
        let commit = self.last_commit + 1;
        let end = start + (pages.len() * FRAME) as u64;
        if end > self.file_length {
            self.grow(disk, end);
        }

        if self.length == 0 {
            let generation = random();
            let header = encode_header(self.id, generation);
            if let Err(error) = disk.write(FileId::Log, 0, &header) {
                return Err(self.trim(disk, error));
            }
            disk.sync(FileId::Log).map_err(sync_failed)?;
            self.generation = generation;
            self.length = HEADER as u64;
        }

        let mut write = || {
            for (i, &(page_no, page)) in pages.iter().enumerate() {
                let frame = Frame {
                    page_no,
                    last: i + 1 == pages.len(),
                    commit,
                    generation: self.generation,
                };
                let offset = start + (i * FRAME) as u64;
                disk.write(FileId::Log, offset, &encode_frame(&frame, page))?;
            }
            Ok(())
        };
        if let Err(error) = write() {
            return Err(self.trim(disk, error));
        }
        disk.sync(FileId::Log).map_err(|error| AppendError {
            error,
            outcome: Outcome::Unknown,
        })?;

        self.last_commit = commit;
        self.length = end;
        // It is longer than `grow` left it if that failed. The next call must
        // not write its zeros over this commit.
        self.file_length = self.file_length.max(end);
        for (i, (no, _)) in pages.iter().enumerate() {
            let offset = start + (i * FRAME + FRAME_HEADER) as u64;
            self.pages.insert(*no, offset);
        }
        Ok(())
    }

    /// Removes what a failed write left at the end of the log.
    fn trim(&mut self, disk: &mut dyn Disk, error: io::Error) -> AppendError {
        // Without the sync, these frames could turn up among those of the
        // next commit after a crash, and pass for part of it.
        let trimmed = disk
            .truncate(FileId::Log, self.length)
            .and_then(|()| disk.sync(FileId::Log));
        self.file_length = self.length;
        let outcome = match trimmed {
            Ok(()) => Outcome::Unchanged,
            Err(_) => Outcome::Unusable,
        };
        AppendError { error, outcome }
    }

    /// Makes the file longer than `end`, by more the longer it already is.
    fn grow(&mut self, disk: &mut dyn Disk, end: u64) {
        let target = end + end.clamp(MIN_GROWTH, MAX_GROWTH);
        let zeros = vec![0; (target - self.file_length) as usize];
        // If there is no space for this, there may still be for the commit.
        if disk.write(FileId::Log, self.file_length, &zeros).is_ok() {
            self.file_length = target;
        }
    }

    /// Empties the log, once all its pages are safely in the main file. If
    /// this fails and leaves the log empty, the log can't be used any more.
    pub fn reset(&mut self, disk: &mut dyn Disk) -> io::Result<()> {
        disk.truncate(FileId::Log, 0)?;
        self.id = self.generation;
        self.last_commit = 0;
        self.length = 0;
        self.file_length = 0;
        self.pages.clear();
        // Without this, a crash during the next commit could leave some of
        // its frames among the old ones, which would look like damage.
        disk.sync(FileId::Log)
    }
}

/// Refuses a file without a valid header that has anything in it, rather than
/// emptying it. All that an interrupted start of a log can leave is zeros, and
/// the first part of a header.
fn check_is_blank(disk: &mut dyn Disk, file_length: u64) -> Result<()> {
    let mut is_log = true;
    let mut is_blank = true;
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0;
    while offset < file_length {
        let length = (file_length - offset).min(buffer.len() as u64) as usize;
        let mut part = &mut buffer[..length];
        disk.read(FileId::Log, offset, part)?;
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
    let name = disk.log_name();
    Err(Error::corrupt(if is_log {
        format!("the log {name} is damaged")
    } else {
        format!(
            "{name} is damaged or not a TradewindDB log, but has the name of this database's log; \
             if it is another program's, move it away or rename the database"
        )
    }))
}

/// Writes the first part of the log again, without changing it.
fn rewrite(disk: &mut dyn Disk, length: u64) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0;
    while offset < length {
        let part = (length - offset).min(buffer.len() as u64) as usize;
        disk.read(FileId::Log, offset, &mut buffer[..part])?;
        disk.write(FileId::Log, offset, &buffer[..part])?;
        offset += part as u64;
    }
    Ok(())
}

/// Reads the main file's id and the generation in the header, or `None` if it isn't valid.
fn read_header(disk: &mut dyn Disk, file_length: u64) -> Result<Option<(u64, u64)>> {
    if file_length < HEADER as u64 {
        return Ok(None);
    }
    let mut bytes = [0; HEADER];
    disk.read(FileId::Log, 0, &mut bytes)?;
    if read_u32(&bytes, HEADER - 4) != crc32c(&[&bytes[..HEADER - 4]]) || bytes[..8] != *MAGIC {
        return Ok(None);
    }
    if read_u32(&bytes, 8) != VERSION || read_u32(&bytes, 12) != PAGE_SIZE as u32 {
        return Err(Error::corrupt(format!(
            "the format of the log {} is not supported",
            disk.log_name()
        )));
    }
    Ok(Some((read_u64(&bytes, 16), read_u64(&bytes, 24))))
}

fn encode_header(id: u64, generation: u64) -> [u8; HEADER] {
    let mut bytes = [0; HEADER];
    bytes[..8].copy_from_slice(MAGIC);
    bytes[8..12].copy_from_slice(&VERSION.to_le_bytes());
    bytes[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
    bytes[16..24].copy_from_slice(&id.to_le_bytes());
    bytes[24..32].copy_from_slice(&generation.to_le_bytes());
    let checksum = crc32c(&[&bytes[..32]]);
    bytes[32..].copy_from_slice(&checksum.to_le_bytes());
    bytes
}

fn encode_frame(frame: &Frame, page: &Page) -> [u8; FRAME] {
    let mut bytes = [0; FRAME];
    bytes[..4].copy_from_slice(&frame.page_no.to_le_bytes());
    bytes[4..8].copy_from_slice(&u32::from(frame.last).to_le_bytes());
    bytes[8..16].copy_from_slice(&frame.commit.to_le_bytes());
    bytes[16..24].copy_from_slice(&frame.generation.to_le_bytes());
    bytes[FRAME_HEADER..].copy_from_slice(page);
    let checksum = frame_checksum(&bytes);
    bytes[FRAME_CHECKSUM..FRAME_HEADER].copy_from_slice(&checksum.to_le_bytes());
    bytes
}

/// Reads a frame's header, or `None` if the frame isn't valid.
fn decode_frame(bytes: &[u8; FRAME]) -> Option<Frame> {
    if read_u32(bytes, FRAME_CHECKSUM) != frame_checksum(bytes) {
        return None;
    }
    Some(Frame {
        page_no: read_u32(bytes, 0),
        last: read_u32(bytes, 4) == 1,
        commit: read_u64(bytes, 8),
        generation: read_u64(bytes, 16),
    })
}

fn frame_checksum(bytes: &[u8; FRAME]) -> u32 {
    crc32c(&[&bytes[..FRAME_CHECKSUM], &bytes[FRAME_HEADER..]])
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
