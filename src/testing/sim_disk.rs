//! A simulated disk for tests, which can crash or fail at any operation.
//!
//! It keeps what has been synced apart from what hasn't. After a crash, any
//! mixture of the unsynced changes may have survived, down to the separate
//! 512-byte sectors of a write. Sectors are atomic, as real drives promise.
//!
//! Several programs can use it, and any of them can be killed. They see each
//! other's writes, synced or not. See [`crate::testing::interleave`] for running them
//! at the same time.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::storage::disk::{Disk, FileId, Lock, LockKind};
use crate::testing::Random;
use crate::testing::interleave::Task;

const SECTOR: u64 = 512;

/// What goes wrong at the chosen operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The power goes off: this and every later operation fails.
    Crash,
    /// This operation fails, and later ones work.
    Error,
    /// The program that does this operation is killed. All that it does from
    /// then on fails, and its locks are released. Other programs go on, and
    /// the system still has what it wrote.
    Kill,
    /// The disk is full: the operation fails, and does nothing at all.
    Full,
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

struct Holder {
    handle: u64,
    program: u64,
    kind: LockKind,
}

#[derive(Default)]
struct State {
    main: SimFile,
    log: SimFile,
    log2: SimFile,
    /// The compact copy, which is only there while the lock folder is.
    compact: SimFile,
    /// What was the main file before the compact copy took its place, until the directory
    /// has been synced.
    replaced: Option<SimFile>,
    /// How often the main file has been replaced.
    replacements: u64,
    /// How many operations that change something there have been.
    operations: u64,
    /// How many syncs of a log have been tried.
    log_syncs: u64,
    /// How many blocks have been written to temporary files.
    temporary_blocks: u64,
    faults: Vec<(u64, Fault)>,
    crashed: bool,
    killed: HashSet<u64>,
    /// Who holds each lock.
    locks: HashMap<String, Vec<Holder>>,
    /// The lock folder that is there now, if any.
    folder: Option<u64>,
    /// What the files have in each folder there ever was. A folder that
    /// has been removed still exists for those who have it open.
    folders: HashMap<u64, HashMap<FileId, Vec<u8>>>,
    /// What to do just before a lock is taken.
    interruption: Option<(Lock, Box<dyn FnOnce() + Send>)>,
    /// What to do the next time that a session sleeps.
    during_sleep: Option<Box<dyn FnOnce() + Send>>,
    /// The time, if there is no schedule that has one.
    clock: Duration,
    /// The last number given to a program or a handle.
    last_id: u64,
}

impl State {
    fn file(&mut self, file: FileId) -> &mut SimFile {
        match file {
            FileId::Main => &mut self.main,
            FileId::Log => &mut self.log,
            FileId::Log2 => &mut self.log2,
            FileId::Compact => &mut self.compact,
            FileId::State | FileId::Claims(_) | FileId::Temporary(_) => {
                unreachable!("this file is in a folder")
            }
        }
    }

    fn new_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// Fails if the program is no longer running.
    fn check_running(&self, program: u64) -> io::Result<()> {
        if self.crashed {
            return Err(io::Error::other("simulated crash"));
        }
        if self.killed.contains(&program) {
            return Err(io::Error::other("simulated kill"));
        }
        Ok(())
    }

    /// Counts an operation, and fails if a fault is due.
    fn operation(&mut self, program: u64) -> io::Result<()> {
        let number = self.operations;
        self.operations += 1;
        self.check_running(program)?;
        match self.faults.iter().find(|(at, _)| *at == number) {
            Some(&(_, fault)) => {
                match fault {
                    Fault::Crash => self.crashed = true,
                    Fault::Error => {}
                    Fault::Full => return Err(io::ErrorKind::StorageFull.into()),
                    Fault::Kill => {
                        self.killed.insert(program);
                        for holders in self.locks.values_mut() {
                            holders.retain(|holder| holder.program != program);
                        }
                    }
                }
                Err(io::Error::other(format!("simulated {fault:?}")))
            }
            _ => Ok(()),
        }
    }
}

/// A handle on a simulated disk.
///
/// A clone is another handle of the same program, as if it had opened the
/// files again. A handle's locks are its own, and are released when it is
/// dropped.
pub struct SimDisk {
    state: Arc<Mutex<State>>,
    program: u64,
    handle: u64,
    /// The program's place in the schedule, if it is one of several that run
    /// at the same time.
    task: Option<Task>,
    /// The lock folder that this handle has open.
    folder: Option<u64>,
    /// Which main file this handle has open, as in [`State::replacements`].
    main: u64,
}

impl Default for SimDisk {
    fn default() -> SimDisk {
        SimDisk::from_state(State::default())
    }
}

impl Clone for SimDisk {
    fn clone(&self) -> SimDisk {
        let main = self.state().replacements;
        SimDisk {
            state: self.state.clone(),
            program: self.program,
            handle: self.state().new_id(),
            task: self.task.clone(),
            folder: None,
            main,
        }
    }
}

impl Drop for SimDisk {
    fn drop(&mut self) {
        let handle = self.handle;
        let mut state = self.state();
        for holders in state.locks.values_mut() {
            holders.retain(|holder| holder.handle != handle);
        }
        drop(state);
        self.wake_all();
    }
}

impl SimDisk {
    fn from_state(mut state: State) -> SimDisk {
        let (program, handle) = (state.new_id(), state.new_id());
        SimDisk {
            state: Arc::new(Mutex::new(state)),
            program,
            handle,
            task: None,
            folder: None,
            main: 0,
        }
    }

    /// A handle for another program.
    pub fn program(&self, task: Option<Task>) -> SimDisk {
        let (program, handle, main) = {
            let mut state = self.state();
            (state.new_id(), state.new_id(), state.replacements)
        };
        SimDisk {
            state: self.state.clone(),
            program,
            handle,
            task,
            folder: None,
            main,
        }
    }

    /// Gives other programs a chance to run. To be called before anything that
    /// they could notice, or that depends on them.
    fn step(&self) {
        if let Some(task) = &self.task {
            task.step();
        }
    }

    /// To be called when a lock may have been released, or a program that
    /// waits for one may have been stopped.
    fn wake_all(&self) {
        if let Some(task) = &self.task {
            task.wake_all();
        }
    }

    /// Does something that can fail, or stop programs.
    fn operation(&self) -> io::Result<()> {
        self.step();
        let result = self.state().operation(self.program);
        if result.is_err() {
            self.wake_all();
        }
        result
    }

    /// Takes a lock if that is possible right now. There is a separate lock
    /// for each name.
    pub fn try_lock(&self, name: &str, kind: LockKind) -> io::Result<bool> {
        self.operation()?;
        Ok(self.take(name, kind))
    }

    /// Takes a lock, and waits for it if necessary. Who gets a lock that
    /// several are waiting for is random.
    pub fn lock(&self, name: &str, kind: LockKind) -> io::Result<()> {
        self.operation()?;
        while !self.take(name, kind) {
            let task = self.task.as_ref();
            task.expect("nobody else can release the lock").block()?;
            self.state().check_running(self.program)?;
        }
        Ok(())
    }

    fn take(&self, name: &str, kind: LockKind) -> bool {
        let mut state = self.state();
        let holders = state.locks.entry(name.into()).or_default();
        // What real systems do then differs.
        let again = holders.iter().any(|holder| holder.handle == self.handle);
        assert!(!again, "the handle has the lock '{name}' already");
        let free = match kind {
            LockKind::Shared => holders.iter().all(|holder| holder.kind == kind),
            LockKind::Exclusive => holders.is_empty(),
        };
        if free {
            holders.push(Holder {
                handle: self.handle,
                program: self.program,
                kind,
            });
        }
        free
    }

    pub fn unlock(&self, name: &str) -> io::Result<()> {
        self.operation()?;
        let mut state = self.state();
        let holders = state.locks.entry(name.into()).or_default();
        let before = holders.len();
        holders.retain(|holder| holder.handle != self.handle);
        assert!(holders.len() < before, "the lock '{name}' wasn't held");
        drop(state);
        self.wake_all();
        Ok(())
    }

    pub fn exists(&self, file: FileId) -> bool {
        self.step();
        if in_folder(file) {
            return self.state().folders[&self.folder.unwrap()].contains_key(&file);
        }
        self.state().file(file).exists
    }

    /// Whether the lock folder is there.
    pub fn has_folder(&self) -> bool {
        self.state().folder.is_some()
    }

    /// Runs something, such as other sessions, the next time that any session
    /// waits for this lock, just before it gets it.
    pub fn interrupt(&self, lock: Lock, action: impl FnOnce() + Send + 'static) {
        self.state().interruption = Some((lock, Box::new(action)));
    }

    /// Runs something the next time that any session sleeps.
    pub fn during_sleep(&self, action: impl FnOnce() + Send + 'static) {
        self.state().during_sleep = Some(Box::new(action));
    }

    /// The name of a lock in the folder that is open.
    fn lock_name(&self, lock: Lock) -> String {
        if lock == Lock::Main {
            return "main".into();
        }
        let folder = self.folder.expect("the lock folder isn't open");
        format!("{folder}: {lock:?}")
    }

    /// Whether this handle's program has been killed.
    pub fn killed(&self) -> bool {
        self.state().killed.contains(&self.program)
    }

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
        SimDisk::from_state(State {
            main: file(main, true),
            log: file(log, has_log),
            log2: file(log2, has_log2),
            ..State::default()
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        let state = self.state.lock();
        state.unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes something go wrong at the operation with this number, counting
    /// from 0 at the last restart. There can be several faults.
    pub fn set_fault(&self, operation: u64, fault: Fault) {
        self.state().faults.push((operation, fault));
    }

    pub fn operations(&self) -> u64 {
        self.state().operations
    }

    pub fn log_syncs(&self) -> u64 {
        self.state().log_syncs
    }

    pub fn temporary_blocks(&self) -> u64 {
        self.state().temporary_blocks
    }

    /// The numbers of the sessions whose temporary files are in the lock folder
    /// that is there now.
    pub fn sessions_with_temporary_files(&self) -> Vec<usize> {
        let state = self.state();
        let Some(folder) = state.folder else {
            return Vec::new();
        };
        let files = state.folders[&folder].keys();
        let mut sessions: Vec<_> = files
            .filter_map(|file| match file {
                FileId::Temporary(session) => Some(*session),
                _ => None,
            })
            .collect();
        sessions.sort();
        sessions
    }

    /// A session's temporary file must not be touched by others. Programs that
    /// have been killed don't hold their locks any more, but do nothing either.
    fn check_session(&self, session: usize) {
        let name = self.lock_name(Lock::Session(session));
        let state = self.state();
        let holders = state.locks.get(&name);
        let mut holders = holders.into_iter().flatten();
        assert!(
            holders.any(|holder| holder.handle == self.handle),
            "session {session} isn't this one"
        );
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
        SimDisk::from_state(State {
            main: state.main.clone(),
            log: state.log.clone(),
            log2: state.log2.clone(),
            compact: state.compact.clone(),
            replaced: state.replaced.clone(),
            folder: state.folder,
            folders: state.folders.clone(),
            crashed: state.crashed,
            ..State::default()
        })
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
        // Without a sync of the directory, a file can still have its old name.
        let main = match &state.replaced {
            Some(old) if random_half(survival) => old,
            _ => &state.main,
        };
        let (mut main, log) = (restart(main), restart(&state.log));
        let log2 = restart(&state.log2);
        let compact = restart(&state.compact);
        // The lock folder may be left, with whatever in it.
        let folder = state.folder.filter(|_| survives());
        let folders = folder.map(|id| {
            let mut content = state.folders[&id].clone();
            if !survives() {
                for file in content.values_mut() {
                    file.truncate(file.len() / 2);
                }
            }
            (id, content)
        });
        let compact = folder.map_or(SimFile::default(), |_| compact);
        // Opening a database creates its file if that is missing.
        main.exists = true;
        SimDisk::from_state(State {
            main,
            log,
            log2,
            compact,
            folder,
            folders: folders.into_iter().collect(),
            last_id: state.last_id,
            ..State::default()
        })
    }
}

/// Whether the old one of two files survives.
fn random_half(survival: Survival) -> bool {
    match survival {
        Survival::None => true,
        Survival::All => false,
        Survival::Sectors(seed) | Survival::Writes(seed) => seed % 2 == 0,
    }
}

fn in_folder(file: FileId) -> bool {
    matches!(
        file,
        FileId::State | FileId::Claims(_) | FileId::Temporary(_)
    )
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
        self.step();
        let mut state = self.state();
        state.check_running(self.program)?;
        if in_folder(file) {
            return Ok(state.folders[&self.folder.unwrap()][&file].len() as u64);
        }
        Ok(state.file(file).content.len() as u64)
    }

    fn read(&mut self, file: FileId, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.step();
        let mut state = self.state();
        state.check_running(self.program)?;
        let content = match file {
            file if in_folder(file) => &state.folders[&self.folder.unwrap()][&file],
            _ => {
                let is_old = file == FileId::Main && self.main != state.replacements;
                assert!(!is_old, "this file has been replaced");
                &state.file(file).content
            }
        };
        let start = offset as usize;
        let bytes = content
            .get(start..start + buffer.len())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        buffer.copy_from_slice(bytes);
        Ok(())
    }

    fn write(&mut self, file: FileId, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.step();
        let mut state = self.state();
        if state.check_running(self.program).is_err() {
            return state.operation(self.program);
        }
        if file == FileId::Compact {
            state.compact.exists = true;
        }
        assert!(
            in_folder(file) || state.file(file).exists,
            "write to a missing file"
        );
        assert!(
            file != FileId::Main || self.main == state.replacements,
            "write to a file that has been replaced"
        );
        if let FileId::Temporary(session) = file {
            drop(state);
            self.check_session(session);
            state = self.state();
            state.temporary_blocks += 1;
        }
        let result = state.operation(self.program);
        // A write that fails may still have done part of its work.
        let done = match &result {
            Ok(()) => bytes,
            Err(e) if e.kind() == io::ErrorKind::StorageFull => &[],
            Err(_) => &bytes[..bytes.len() / 2],
        };
        if in_folder(file) {
            let files = state.folders.get_mut(&self.folder.unwrap());
            let content = files.unwrap().entry(file).or_default();
            write(content, offset, done);
        } else {
            let file = state.file(file);
            write(&mut file.content, offset, done);
            file.unsynced.push(Change::Write(offset, done.to_vec()));
        }
        drop(state);
        if result.is_err() {
            self.wake_all();
        }
        result
    }

    fn truncate(&mut self, file: FileId, length: u64) -> io::Result<()> {
        self.operation()?;
        let mut state = self.state();
        if in_folder(file) {
            let files = state.folders.get_mut(&self.folder.unwrap());
            let content = files.unwrap().entry(file).or_default();
            content.resize(length as usize, 0);
            return Ok(());
        }
        let file = state.file(file);
        file.content.resize(length as usize, 0);
        file.unsynced.push(Change::Truncate(length));
        Ok(())
    }

    fn sync(&mut self, file: FileId) -> io::Result<()> {
        let result = self.operation();
        let mut state = self.state();
        state.log_syncs += u64::from(file != FileId::Main);
        let running = state.check_running(self.program).is_ok();
        let file = state.file(file);
        if result.is_err() {
            if running {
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
        self.operation()?;
        let mut state = self.state();
        state.replaced = None;
        for file in [FileId::Main, FileId::Log, FileId::Log2] {
            let file = state.file(file);
            file.exists_synced = file.exists;
        }
        Ok(())
    }

    fn exists(&mut self, file: FileId) -> bool {
        SimDisk::exists(self, file)
    }

    fn create_log(&mut self, log: FileId) -> io::Result<()> {
        self.operation()?;
        let mut state = self.state();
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
        self.operation()?;
        let mut state = self.state();
        let log = state.file(log);
        log.exists = false;
        log.content.clear();
        Ok(())
    }

    fn open_main(&mut self) -> io::Result<()> {
        self.step();
        let current = self.state().replacements;
        self.main = current;
        Ok(())
    }

    fn replace_main(&mut self) -> io::Result<()> {
        self.operation()?;
        let mut state = self.state();
        assert!(state.compact.exists && state.replaced.is_none());
        let new = std::mem::take(&mut state.compact);
        let old = std::mem::replace(&mut state.main, new);
        state.main.exists_synced = true;
        state.replaced = Some(old);
        state.replacements += 1;
        let current = state.replacements;
        drop(state);
        self.main = current;
        Ok(())
    }

    fn remove_compact(&mut self) {
        if self.operation().is_ok() {
            self.state().compact = SimFile::default();
        }
    }

    fn share(&mut self, _: &File) {}

    fn name(&self, file: FileId) -> String {
        match file {
            FileId::Main => "simulated",
            FileId::Log => "simulated-log",
            FileId::Log2 => "simulated-log2",
            FileId::State | FileId::Claims(_) | FileId::Temporary(_) | FileId::Compact => {
                "simulated-lock"
            }
        }
        .into()
    }

    fn temporary_files(&mut self) -> Vec<usize> {
        self.step();
        self.sessions_with_temporary_files()
    }

    fn remove_temporary(&mut self, session: usize) {
        if self.operation().is_ok() {
            self.check_session(session);
            let mut state = self.state();
            let files = state.folders.get_mut(&self.folder.unwrap());
            files.unwrap().remove(&FileId::Temporary(session));
        }
    }

    fn open_folder(&mut self) -> io::Result<()> {
        self.operation()?;
        let mut state = self.state();
        let id = match state.folder {
            Some(id) => id,
            None => {
                let id = state.new_id();
                state.folder = Some(id);
                state
                    .folders
                    .insert(id, HashMap::from([(FileId::State, Vec::new())]));
                id
            }
        };
        drop(state);
        self.folder = Some(id);
        Ok(())
    }

    fn folder_is_current(&mut self) -> io::Result<bool> {
        self.step();
        let state = self.state();
        state.check_running(self.program)?;
        Ok(state.folder == self.folder)
    }

    fn remove_folder(&mut self) {
        if self.operation().is_ok() {
            let handle = self.handle;
            let mut state = self.state();
            assert!(state.folder == self.folder, "this is another folder");
            state.folder = None;
            state.compact = SimFile::default();
            for holders in state.locks.values_mut() {
                holders.retain(|holder| holder.handle != handle);
            }
            drop(state);
            self.wake_all();
        }
    }

    fn lock(&mut self, lock: Lock, kind: LockKind) -> io::Result<()> {
        let interruption = self.state().interruption.take_if(|(at, _)| *at == lock);
        if let Some((_, action)) = interruption {
            action();
        }
        SimDisk::lock(self, &self.lock_name(lock), kind)
    }

    fn try_lock(&mut self, lock: Lock, kind: LockKind) -> io::Result<bool> {
        SimDisk::try_lock(self, &self.lock_name(lock), kind)
    }

    fn close(&mut self, _file: FileId) {}

    fn now(&mut self) -> Duration {
        match &self.task {
            Some(task) => task.now(),
            None => self.state().clock,
        }
    }

    fn sleep(&mut self, time: Duration) {
        let action = self.state().during_sleep.take();
        if let Some(action) = action {
            action();
        }
        match &self.task {
            Some(task) => task.sleep(time),
            None => self.state().clock += time,
        }
    }

    fn unlock(&mut self, lock: Lock) {
        // An error doesn't keep the lock from being released.
        let _ = self.operation();
        let (name, handle) = (self.lock_name(lock), self.handle);
        if let Some(holders) = self.state().locks.get_mut(&name) {
            holders.retain(|holder| holder.handle != handle);
        }
        self.wake_all();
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
