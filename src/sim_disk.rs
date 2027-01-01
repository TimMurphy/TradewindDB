//! A simulated disk for tests, which can crash or fail at any operation.
//!
//! It keeps what has been synced apart from what hasn't. After a crash, any
//! mixture of the unsynced changes may have survived, down to the separate
//! 512-byte sectors of a write. Sectors are atomic, as real drives promise.

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::storage::disk::{Disk, FileId};
use crate::test_util::Random;

const SECTOR: u64 = 512;

/// What goes wrong at the chosen operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The power goes off: this and every later operation fails.
    Crash,
    /// This operation fails, and later ones work.
    Error,
}

/// Which unsynced changes survive a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Survival {
    None,
    All,
    /// Each sector of each write by itself, chosen with this seed.
    Sectors(u64),
    /// Each write as a whole, chosen with this seed. Complete pages in the
    /// wrong combination are the hardest to notice.
    Writes(u64),
}

#[derive(Debug, Clone)]
enum Change {
    Write(u64, Vec<u8>),
    Truncate(u64),
}

#[derive(Default, Clone)]
struct SimFile {
    exists: bool,
    content: Vec<u8>,
    synced: Vec<u8>,
    unsynced: Vec<Change>,
    /// How many of the unsynced changes were part of a sync that failed. The
    /// system then considers them written, so no later sync writes them.
    given_up: usize,
    /// Whether the synced directory has the file.
    exists_synced: bool,
}

#[derive(Default)]
struct State {
    main: SimFile,
    log: SimFile,
    log2: SimFile,
    /// How many operations that change something there have been.
    operations: u64,
    faults: Vec<(u64, Fault)>,
    crashed: bool,
}

impl State {
    fn file(&mut self, file: FileId) -> &mut SimFile {
        match file {
            FileId::Main => &mut self.main,
            FileId::Log => &mut self.log,
            FileId::Log2 => &mut self.log2,
        }
    }

    /// Counts an operation, and fails if a fault is due.
    fn operation(&mut self) -> io::Result<()> {
        let number = self.operations;
        self.operations += 1;
        if self.crashed {
            return Err(io::Error::other("simulated crash"));
        }
        match self.faults.iter().find(|(at, _)| *at == number) {
            Some(&(_, fault)) => {
                self.crashed = fault == Fault::Crash;
                Err(io::Error::other(format!("simulated {fault:?}")))
            }
            _ => Ok(()),
        }
    }
}

/// A handle on a simulated disk. Clones share the disk.
#[derive(Clone, Default)]
pub struct SimDisk(Arc<Mutex<State>>);

impl SimDisk {
    /// An empty disk, on which a new database has just been given its file.
    pub fn new() -> SimDisk {
        let disk = SimDisk::default();
        disk.state().main.exists = true;
        disk
    }

    /// A disk with these files, all synced. An empty log doesn't exist.
    pub fn with_content(main: Vec<u8>, log: Vec<u8>, log2: Vec<u8>) -> SimDisk {
        let file = |content: Vec<u8>, exists| SimFile {
            exists,
            synced: content.clone(),
            content,
            unsynced: Vec::new(),
            given_up: 0,
            exists_synced: exists,
        };
        let (has_log, has_log2) = (!log.is_empty(), !log2.is_empty());
        SimDisk(Arc::new(Mutex::new(State {
            main: file(main, true),
            log: file(log, has_log),
            log2: file(log2, has_log2),
            ..State::default()
        })))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Makes something go wrong at the operation with this number, counting
    /// from 0 at the last restart. There can be several faults.
    pub fn set_fault(&self, operation: u64, fault: Fault) {
        self.state().faults.push((operation, fault));
    }

    pub fn operations(&self) -> u64 {
        self.state().operations
    }

    pub fn crashed(&self) -> bool {
        self.state().crashed
    }

    pub fn content(&self, file: FileId) -> Vec<u8> {
        self.state().file(file).content.clone()
    }

    /// Changes one byte behind the database's back.
    pub fn damage(&self, file: FileId, offset: usize, byte: u8) {
        self.state().file(file).content[offset] = byte;
    }

    /// Lets the disk be used again after a crash that turns out to have been
    /// of the program only. The operating system still has all its writes,
    /// but those that weren't synced can still be lost.
    pub fn revive(&self) {
        let mut state = self.state();
        state.crashed = false;
        state.faults.clear();
        state.operations = 0;
    }

    /// A separate copy of the disk, unsynced changes included.
    pub fn fork(&self) -> SimDisk {
        let state = self.state();
        SimDisk(Arc::new(Mutex::new(State {
            main: state.main.clone(),
            log: state.log.clone(),
            log2: state.log2.clone(),
            crashed: state.crashed,
            ..State::default()
        })))
    }

    /// The disk after a power failure and a restart.
    pub fn restart(&self, survival: Survival) -> SimDisk {
        let state = self.state();
        let mut random = Random::new(match survival {
            Survival::Sectors(seed) | Survival::Writes(seed) => seed,
            _ => 0,
        });
        let mut survives = || match survival {
            Survival::None => false,
            Survival::All => true,
            Survival::Sectors(_) | Survival::Writes(_) => random.below(2) == 0,
        };
        let mut restart = |file: &SimFile| {
            let exists = if survives() {
                file.exists
            } else {
                file.exists_synced
            };
            let mut content = file.synced.clone();
            for change in &file.unsynced {
                match change {
                    Change::Truncate(length) => {
                        if survives() {
                            content.resize(*length as usize, 0);
                        }
                    }
                    Change::Write(offset, bytes) if matches!(survival, Survival::Writes(_)) => {
                        if survives() {
                            write(&mut content, *offset, bytes);
                        }
                    }
                    Change::Write(offset, bytes) => {
                        for (offset, sector) in sectors(*offset, bytes) {
                            if survives() {
                                write(&mut content, offset, sector);
                            }
                        }
                    }
                }
            }
            if !exists {
                content.clear();
            }
            SimFile {
                exists,
                synced: content.clone(),
                content,
                unsynced: Vec::new(),
                given_up: 0,
                exists_synced: exists,
            }
        };
        let (mut main, log) = (restart(&state.main), restart(&state.log));
        let log2 = restart(&state.log2);
        // Opening a database creates its file if that is missing.
        main.exists = true;
        SimDisk(Arc::new(Mutex::new(State {
            main,
            log,
            log2,
            ..State::default()
        })))
    }
}

/// Splits a write where it crosses from one sector to the next.
fn sectors(mut offset: u64, mut bytes: &[u8]) -> Vec<(u64, &[u8])> {
    let mut sectors = Vec::new();
    while !bytes.is_empty() {
        let length = (SECTOR - offset % SECTOR).min(bytes.len() as u64);
        let (sector, rest) = bytes.split_at(length as usize);
        sectors.push((offset, sector));
        offset += length;
        bytes = rest;
    }
    sectors
}

fn write(content: &mut Vec<u8>, offset: u64, bytes: &[u8]) {
    let (start, end) = (offset as usize, offset as usize + bytes.len());
    if content.len() < end {
        content.resize(end, 0);
    }
    content[start..end].copy_from_slice(bytes);
}

impl Disk for SimDisk {
    fn length(&mut self, file: FileId) -> io::Result<u64> {
        Ok(self.state().file(file).content.len() as u64)
    }

    fn read(&mut self, file: FileId, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        let mut state = self.state();
        let content = &state.file(file).content;
        let start = offset as usize;
        let bytes = content
            .get(start..start + buffer.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buffer.copy_from_slice(bytes);
        Ok(())
    }

    fn write(&mut self, file: FileId, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.state();
        assert!(state.file(file).exists, "write to a missing file");
        let alive = !state.crashed;
        let result = state.operation();
        // A write that fails may still have done part of its work.
        let done = match result {
            Ok(()) => bytes,
            Err(_) if alive => &bytes[..bytes.len() / 2],
            Err(_) => &[],
        };
        let file = state.file(file);
        write(&mut file.content, offset, done);
        file.unsynced.push(Change::Write(offset, done.to_vec()));
        result
    }

    fn truncate(&mut self, file: FileId, length: u64) -> io::Result<()> {
        let mut state = self.state();
        state.operation()?;
        let file = state.file(file);
        file.content.resize(length as usize, 0);
        file.unsynced.push(Change::Truncate(length));
        Ok(())
    }

    fn sync(&mut self, file: FileId) -> io::Result<()> {
        let mut state = self.state();
        let result = state.operation();
        let crashed = state.crashed;
        let file = state.file(file);
        if result.is_err() {
            if !crashed {
                file.given_up = file.unsynced.len();
            }
            return result;
        }
        for (i, change) in file.unsynced.drain(..).enumerate() {
            match change {
                // File systems keep a journal of changes to a file's length.
                Change::Truncate(length) => file.synced.resize(length as usize, 0),
                Change::Write(offset, bytes) => {
                    if i >= file.given_up {
                        write(&mut file.synced, offset, &bytes);
                    }
                }
            }
        }
        file.given_up = 0;
        Ok(())
    }

    fn sync_directory(&mut self) -> io::Result<()> {
        let mut state = self.state();
        state.operation()?;
        for file in [FileId::Main, FileId::Log, FileId::Log2] {
            let file = state.file(file);
            file.exists_synced = file.exists;
        }
        Ok(())
    }

    fn exists(&self, file: FileId) -> bool {
        self.state().file(file).exists
    }

    fn create_log(&mut self, log: FileId) -> io::Result<()> {
        let mut state = self.state();
        state.operation()?;
        let log = state.file(log);
        assert!(!log.exists, "the log is there already");
        *log = SimFile {
            exists: true,
            exists_synced: log.exists_synced,
            ..SimFile::default()
        };
        Ok(())
    }

    fn remove_log(&mut self, log: FileId) -> io::Result<()> {
        let mut state = self.state();
        state.operation()?;
        let log = state.file(log);
        log.exists = false;
        log.content.clear();
        Ok(())
    }

    fn name(&self, file: FileId) -> String {
        match file {
            FileId::Main => "simulated",
            FileId::Log => "simulated-log",
            FileId::Log2 => "simulated-log2",
        }
        .into()
    }
}

/// Counts how often each byte of a page is written, to test [`sectors`].
#[test]
fn sectors_cover_a_write_once() {
    let bytes = vec![1; 2000];
    let mut seen: HashMap<u64, u32> = HashMap::new();
    for (offset, sector) in sectors(700, &bytes) {
        assert_eq!(offset / 512, (offset + sector.len() as u64 - 1) / 512);
        for i in 0..sector.len() as u64 {
            *seen.entry(offset + i).or_default() += 1;
        }
    }
    assert_eq!(seen.len(), 2000);
    assert!(seen.values().all(|&count| count == 1));
}
