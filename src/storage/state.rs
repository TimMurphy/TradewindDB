//! What the sessions that have a database open tell each other.
//!
//! It is in a small file in the lock folder: how far each log goes, which one
//! commits go to, how much of it has been synced, and the header of the newest
//! version of the database. Only
//! a session that holds [`Lock::Commit`](super::disk::Lock::Commit) changes
//! it, but any can read it at any time.
//!
//! The file has two slots, which are written in turn. If a session is killed while
//! writing one, there is still the other. But whoever reads the file without that lock
//! can't rely on the other one: there can have been two changes since it was read, and
//! then it is outdated. Nothing here has to survive a crash of the system: the
//! first session to open a database writes it from what is in the logs.
//!
//! Before the slots, the file has magic bytes, so that another program's file
//! isn't taken for it, and the version of the rules by which sessions share the
//! database. Those with different ones can't have it open at the same time.
//! For them to find that out, this start of the file, [`Lock::Gate`] and
//! [`Lock::Open`] have to stay as they are in every version.
//!
//! [`Lock::Gate`]: super::disk::Lock::Gate
//! [`Lock::Open`]: super::disk::Lock::Open

use std::io;

use super::checksum::crc32c;
use super::disk::{Disk, FileId};
use super::pager::Header;

/// The numbers in a slot, before its checksum.
const FIELDS: usize = 26;
const SLOT: usize = FIELDS * 8 + 4;

pub const MAGIC: &[u8; 8] = b"TRADEWST";

/// Has to change with anything that sessions have to agree on: the files in the
/// lock folder, when which lock is taken, the formats of the logs and of the
/// main file, and what a commit has to keep up to date. The first version
/// had its slots right after the magic bytes, and no number. From version 9 on,
/// indexes can get other root pages. From version 10 on, another file can take the
/// place of the main one while somebody waits to open the database, and from version 11
/// on, the list of free pages can have whole trees.
const VERSION: u32 = 11;

/// The magic bytes, the version, and a checksum of both.
const START: usize = MAGIC.len() + 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogStatus {
    /// There is no such file, as far as is known. One that turns up belongs to
    /// somebody else.
    #[default]
    Absent,
    /// The file has nothing in it, and this has been synced.
    Empty,
    /// The file has a header, and may have commits.
    InUse,
    /// The file has been copied to the main file, or an attempt to start it
    /// was interrupted. It has to be emptied before it is used again.
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LogState {
    pub status: LogStatus,
    /// The version of its format.
    pub version: u32,
    pub generation: u64,
    /// The number of the last commit before it.
    pub start: u64,
    /// The number of its last commit, if it has any.
    pub last_commit: u64,
    /// The length of the part that holds commits.
    pub length: u64,
    /// The length of the file, including the zeros at the end.
    pub file_length: u64,
    /// Whether the directory has been synced since the file was created or
    /// the first session opened the database.
    pub entry_synced: bool,
}

impl LogState {
    pub fn has_commits(&self) -> bool {
        self.status == LogStatus::InUse && self.last_commit > self.start
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct State {
    /// Counts the changes of the state.
    pub sequence: u64,
    /// Set if what is on the disk has become unknown. Every session then has
    /// to close the database.
    pub failed: bool,
    /// Set while the current log is being written. If nobody is doing that, a
    /// session was killed, and what it left has to be removed.
    pub busy: bool,
    /// Set while the current log's commits are being synced. If nobody is doing
    /// that, a session was killed, or had an error that it couldn't report,
    /// and nobody knows whether the system still has to write them.
    pub syncing: bool,
    /// Whether the main file has been synced since the first session opened
    /// the database.
    pub main_synced: bool,
    /// The index of the log that commits go to.
    pub current: usize,
    /// The number of the last commit, which may not have been synced yet.
    pub last_commit: u64,
    /// As of the last commit, except that the id is that of the main file as
    /// it is now.
    pub header: Header,
    /// The last commit that is known to be synced. Snapshots only have commits
    /// up to this one, so that nobody sees anything that can still be lost.
    pub synced: u64,
    /// As of that commit, with the same id as the other header.
    pub synced_header: Header,
    /// How much of the current log is known to be synced, at least.
    pub synced_length: u64,
    pub logs: [LogState; 2],
}

/// What the file starts with.
fn start() -> [u8; START] {
    let mut start = [0; START];
    start[..8].copy_from_slice(MAGIC);
    start[8..12].copy_from_slice(&VERSION.to_le_bytes());
    let checksum = crc32c(&[&start[..12]]);
    start[12..].copy_from_slice(&checksum.to_le_bytes());
    start
}

impl State {
    /// To be called when all commits have been synced.
    pub fn all_synced(&mut self) {
        self.syncing = false;
        self.synced = self.last_commit;
        self.synced_header = self.header;
        self.synced_length = self.logs[self.current].length;
    }

    fn encode(&self) -> [u8; SLOT] {
        let (header, synced) = (&self.header, &self.synced_header);
        let mut fields = vec![
            self.sequence,
            u64::from(self.failed),
            u64::from(self.busy),
            u64::from(self.main_synced),
            self.current as u64,
            self.last_commit,
            header.id,
            u64::from(header.page_count) << 32 | u64::from(header.catalog_root),
            u64::from(header.first_free) << 32 | u64::from(header.schema_version),
            u64::from(self.syncing),
            self.synced,
            self.synced_length,
            u64::from(synced.page_count) << 32 | u64::from(synced.catalog_root),
            u64::from(synced.first_free) << 32 | u64::from(synced.schema_version),
        ];
        for log in &self.logs {
            fields.extend([
                u64::from(log.version) << 32 | u64::from(log.entry_synced) << 8 | log.status as u64,
                log.generation,
                log.start,
                log.last_commit,
                log.length,
                log.file_length,
            ]);
        }
        let mut slot = [0; SLOT];
        for (chunk, field) in slot.as_chunks_mut::<8>().0.iter_mut().zip(fields) {
            *chunk = field.to_le_bytes();
        }
        let checksum = crc32c(&[&slot[..FIELDS * 8]]);
        slot[FIELDS * 8..].copy_from_slice(&checksum.to_le_bytes());
        slot
    }

    /// Returns `None` if the slot has never been written, or not completely.
    fn decode(slot: &[u8]) -> Option<State> {
        let (fields, checksum) = slot.split_at(FIELDS * 8);
        if crc32c(&[fields]).to_le_bytes() != *checksum {
            return None;
        }
        let mut numbers = fields.as_chunks::<8>().0.iter();
        let mut next = || numbers.next().map_or(0, |field| u64::from_le_bytes(*field));
        let halves = |field: u64| ((field >> 32) as u32, field as u32);
        let mut state = State {
            sequence: next(),
            failed: next() != 0,
            busy: next() != 0,
            main_synced: next() != 0,
            current: usize::from(next() != 0),
            last_commit: next(),
            ..State::default()
        };
        state.header.id = next();
        (state.header.page_count, state.header.catalog_root) = halves(next());
        (state.header.first_free, state.header.schema_version) = halves(next());
        state.syncing = next() != 0;
        state.synced = next();
        state.synced_length = next();
        let synced = &mut state.synced_header;
        synced.id = state.header.id;
        (synced.page_count, synced.catalog_root) = halves(next());
        (synced.first_free, synced.schema_version) = halves(next());
        for log in &mut state.logs {
            let (version, flags) = halves(next());
            *log = LogState {
                status: match flags & 0xFF {
                    0 => LogStatus::Absent,
                    1 => LogStatus::Empty,
                    2 => LogStatus::InUse,
                    _ => LogStatus::Retired,
                },
                version,
                entry_synced: flags >> 8 != 0,
                generation: next(),
                start: next(),
                last_commit: next(),
                length: next(),
                file_length: next(),
            };
        }
        (state.sequence > 0).then_some(state)
    }

    /// Whether the sessions that have the database open share it in the same
    /// way as this version. To be called with [`Lock::Gate`] while somebody has
    /// [`Lock::Open`], because the file then has its start.
    ///
    /// [`Lock::Gate`]: super::disk::Lock::Gate
    /// [`Lock::Open`]: super::disk::Lock::Open
    pub fn is_shared_by_this_version(disk: &mut dyn Disk) -> io::Result<bool> {
        let mut found = [0; START];
        if disk.length(FileId::State)? < START as u64 {
            return Ok(false);
        }
        disk.read(FileId::State, 0, &mut found)?;
        Ok(found == start())
    }

    /// Reads the newest state. Returns `None` if there is none. The caller has to hold the
    /// lock for commits.
    pub fn read(disk: &mut dyn Disk) -> io::Result<Option<State>> {
        let slots = State::read_slots(disk)?;
        let states = slots.chunks(SLOT).filter_map(State::decode);
        Ok(states.max_by_key(|state| state.sequence))
    }

    /// Reads a state that was the newest at some moment during this, without the lock for
    /// commits. Returns `None` if that isn't certain, because one of the slots isn't
    /// complete.
    pub fn read_unlocked(disk: &mut dyn Disk) -> io::Result<Option<State>> {
        let slots = State::read_slots(disk)?;
        let mut newest: Option<State> = None;
        for slot in slots.chunks(SLOT) {
            match State::decode(slot) {
                Some(state) if newest.is_none_or(|other| other.sequence < state.sequence) => {
                    newest = Some(state);
                }
                Some(_) => {}
                // There has only been one state so far.
                None if slot.iter().all(|&byte| byte == 0) => {}
                None => return Ok(None),
            }
        }
        Ok(newest)
    }

    fn read_slots(disk: &mut dyn Disk) -> io::Result<[u8; 2 * SLOT]> {
        let mut file = [0; START + 2 * SLOT];
        let length = disk.length(FileId::State)?.min(file.len() as u64) as usize;
        disk.read(FileId::State, 0, &mut file[..length])?;
        let mut slots = [0; 2 * SLOT];
        slots.copy_from_slice(&file[START..]);
        Ok(slots)
    }

    /// Writes the state over the older of the two slots.
    pub fn write(&self, disk: &mut dyn Disk) -> io::Result<()> {
        let slot = START as u64 + self.sequence % 2 * SLOT as u64;
        disk.write(FileId::State, slot, &self.encode())
    }

    /// Replaces the whole file, whatever it has. Nobody else may be using it.
    pub fn write_first(&self, disk: &mut dyn Disk) -> io::Result<()> {
        disk.truncate(FileId::State, 0)?;
        let mut file = start().to_vec();
        file.resize(START + 2 * SLOT, 0);
        let slot = START + (self.sequence % 2) as usize * SLOT;
        file[slot..slot + SLOT].copy_from_slice(&self.encode());
        disk.write(FileId::State, 0, &file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::sim_disk::{Fault, SimDisk};

    #[test]
    fn a_state_survives_an_interrupted_write_of_the_next() {
        let state = |sequence| State {
            sequence,
            failed: false,
            busy: true,
            main_synced: true,
            current: 1,
            last_commit: 1 << 40,
            header: Header {
                page_count: 5,
                catalog_root: 1,
                id: u64::MAX,
                first_free: 4,
                schema_version: 7,
            },
            syncing: true,
            synced: 1 << 39,
            synced_header: Header {
                page_count: 3,
                catalog_root: 1,
                id: u64::MAX,
                first_free: 2,
                schema_version: 6,
            },
            synced_length: 4000,
            logs: [
                LogState::default(),
                LogState {
                    status: LogStatus::InUse,
                    version: 2,
                    generation: 9,
                    start: 3,
                    last_commit: sequence,
                    length: 5000,
                    file_length: 6000,
                    entry_synced: true,
                },
            ],
        };
        let mut disk = SimDisk::new();
        disk.open_folder().unwrap();
        assert_eq!(State::read(&mut disk).unwrap(), None);
        state(1).write_first(&mut disk).unwrap();
        let first = State::read_unlocked(&mut disk).unwrap();
        assert_eq!(first, Some(state(1)));
        for sequence in 2..6 {
            state(sequence).write(&mut disk).unwrap();
            assert_eq!(State::read(&mut disk).unwrap(), Some(state(sequence)));
            let unlocked = State::read_unlocked(&mut disk).unwrap();
            assert_eq!(unlocked, Some(state(sequence)));
            // Half of it is written all the same.
            disk.set_fault(disk.operations(), Fault::Error);
            assert!(state(sequence + 1).write(&mut disk).is_err());
            assert_eq!(State::read(&mut disk).unwrap(), Some(state(sequence)));
            // Without the lock, this could have been outdated.
            assert_eq!(State::read_unlocked(&mut disk).unwrap(), None);
        }
    }

    /// Nobody may see a state from before one that was there already, or a session could
    /// miss its own commits.
    #[test]
    fn a_state_is_never_outdated() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
        use std::time::{Duration, Instant};

        let name = format!("tradewind-state-{}.tradewind", std::process::id());
        let path = std::env::temp_dir().join(name);
        let open = || {
            let mut disk = crate::storage::disk::RealDisk::open(&path).unwrap();
            disk.open_folder().unwrap();
            disk
        };
        let state = |sequence| State {
            sequence,
            ..State::default()
        };
        let mut writer = open();
        state(1).write_first(&mut writer).unwrap();
        let (written, done) = (AtomicU64::new(1), AtomicBool::new(false));
        std::thread::scope(|scope| {
            let readers: Vec<_> = (0..12)
                .map(|_| {
                    scope.spawn(|| {
                        let mut disk = open();
                        let (mut outdated, mut reads) = (0, 0);
                        while !done.load(SeqCst) {
                            let before = written.load(SeqCst);
                            if let Some(found) = State::read_unlocked(&mut disk).unwrap() {
                                reads += 1;
                                outdated += u64::from(found.sequence < before);
                            }
                        }
                        (outdated, reads)
                    })
                })
                .collect();
            let end = Instant::now() + Duration::from_secs(1);
            while Instant::now() < end {
                let next = written.load(SeqCst) + 1;
                state(next).write(&mut writer).unwrap();
                written.store(next, SeqCst);
            }
            done.store(true, SeqCst);
            let counts: Vec<(u64, u64)> = readers.into_iter().map(|r| r.join().unwrap()).collect();
            let outdated: u64 = counts.iter().map(|(outdated, _)| outdated).sum();
            assert_eq!(outdated, 0, "{counts:?}");
        });
    }
}
