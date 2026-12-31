//! A simulated disk for tests, which can crash or fail at any operation.
//!
//! It keeps what has been synced apart from what hasn't. After a crash, any
//! mixture of the unsynced changes may have survived: each 512-byte sector
//! of each write by itself, in no particular order. Sectors are atomic, as
//! real drives promise.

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
    Random(u64),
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
    /// Whether the synced directory has the file.
    exists_synced: bool,
}

#[derive(Default)]
struct State {
    main: SimFile,
    log: SimFile,
    /// How many operations that change something there have been.
    operations: u64,
    fault: Option<(u64, Fault)>,
    crashed: bool,
}

impl State {
    fn file(&mut self, file: FileId) -> &mut SimFile {
        match file {
            FileId::Main => &mut self.main,
            FileId::Log => &mut self.log,
        }
    }

    /// Counts an operation, and fails if a fault is due.
    fn operation(&mut self) -> io::Result<()> {
        let number = self.operations;
        self.operations += 1;
        if self.crashed {
            return Err(io::Error::other("simulated crash"));
        }
        match self.fault {
            Some((at, fault)) if at == number => {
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

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap()
    }

    /// Makes something go wrong at the operation with this number, counting
    /// from 0 at the last restart.
    pub fn set_fault(&self, operation: u64, fault: Fault) {
        self.state().fault = Some((operation, fault));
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

    /// The disk after a crash and a restart.
    pub fn restart(&self, survival: Survival) -> SimDisk {
        let state = self.state();
        let mut random = Random::new(match survival {
            Survival::Random(seed) => seed,
            _ => 0,
        });
        let mut survives = || match survival {
            Survival::None => false,
            Survival::All => true,
            Survival::Random(_) => random.below(2) == 0,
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
                exists_synced: exists,
            }
        };
        let (mut main, log) = (restart(&state.main), restart(&state.log));
        // Opening a database creates its file if that is missing.
        main.exists = true;
        SimDisk(Arc::new(Mutex::new(State {
            main,
            log,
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
        state.operation()?;
        let file = state.file(file);
        file.synced = file.content.clone();
        file.unsynced.clear();
        Ok(())
    }

    fn sync_directory(&mut self) -> io::Result<()> {
        let mut state = self.state();
        state.operation()?;
        for file in [FileId::Main, FileId::Log] {
            let file = state.file(file);
            file.exists_synced = file.exists;
        }
        Ok(())
    }

    fn log_exists(&self) -> bool {
        self.state().log.exists
    }

    fn create_log(&mut self) -> io::Result<()> {
        let mut state = self.state();
        state.operation()?;
        state.log = SimFile {
            exists: true,
            exists_synced: state.log.exists_synced,
            ..SimFile::default()
        };
        Ok(())
    }

    fn remove_log(&mut self) -> io::Result<()> {
        let mut state = self.state();
        state.operation()?;
        state.log.exists = false;
        state.log.content.clear();
        Ok(())
    }

    fn log_name(&self) -> String {
        "simulated-wal".into()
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
