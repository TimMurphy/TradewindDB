//! Access to a database's files.
//!
//! The rest of the storage layer goes through the [`Disk`] trait, so that
//! tests can swap the real files for ones that crash or fail on demand.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{claims, pager, state, temporary};
use crate::error::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileId {
    /// The database file itself.
    Main,
    /// The first of the two write-ahead logs, which only exist while they are
    /// needed.
    Log,
    /// The second write-ahead log.
    Log2,
    /// What the sessions tell each other, in the lock folder. It never has to
    /// survive a crash.
    State,
    /// The rows that the transaction of the session with this number has
    /// claimed, also in the lock folder.
    Claims(usize),
    /// What the session with this number doesn't have space for in memory, also
    /// in the lock folder.
    Temporary(usize),
    /// A compact copy of the database that is being made, also in the lock folder. It is
    /// going to take the place of the main file.
    Compact,
}

/// The logs, which are used in turn.
pub const LOGS: [FileId; 2] = [FileId::Log, FileId::Log2];

/// The locks that sessions coordinate with. All but one are files in the lock
/// folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    /// The main file itself. Somebody who can't write to the database holds it for
    /// as long as they have it open.
    Main,
    /// Held while opening or closing the database.
    Gate,
    /// Shared by every session that has the database open.
    Open,
    /// Held while copying a log to the main file.
    Checkpoint,
    /// Held while syncing the commits in a log.
    Sync,
    /// Held while writing a commit, and for anything else that changes the
    /// state.
    Commit,
    /// Shared by the snapshots that were taken while commits went to this log.
    Snapshots(usize),
    /// Held while using the files with claims.
    Claims,
    /// Held by the session with this number.
    Session(usize),
}

/// The locks that always have a file, except for the gate.
const LOCKS: [Lock; 7] = [
    Lock::Open,
    Lock::Checkpoint,
    Lock::Sync,
    Lock::Commit,
    Lock::Claims,
    Lock::Snapshots(0),
    Lock::Snapshots(1),
];

impl Lock {
    /// The name of its file in the lock folder.
    fn name(self) -> String {
        match self {
            Lock::Main => unreachable!("this lock isn't in the folder"),
            Lock::Gate => "gate".into(),
            Lock::Open => "open".into(),
            Lock::Checkpoint => "checkpoint".into(),
            Lock::Sync => "sync".into(),
            Lock::Commit => "commit".into(),
            Lock::Claims => "claims".into(),
            Lock::Snapshots(log) => format!("snapshots-{}", log + 1),
            Lock::Session(session) => format!("session-{}", session + 1),
        }
    }
}

/// How a lock can be held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    Shared,
    Exclusive,
}

/// One session's access to a database's files, and the directory that they are in.
///
/// Nothing is certain to survive a crash until it has been synced: a file's
/// content by [`Disk::sync`], and its existence by [`Disk::sync_directory`].
pub trait Disk: Send + Sync {
    /// The length of a file, or 0 for a log that doesn't exist.
    fn length(&mut self, file: FileId) -> io::Result<u64>;
    fn read(&mut self, file: FileId, offset: u64, buffer: &mut [u8]) -> io::Result<()>;
    /// Writes all of `bytes`, making the file longer if necessary.
    fn write(&mut self, file: FileId, offset: u64, bytes: &[u8]) -> io::Result<()>;
    fn truncate(&mut self, file: FileId, length: u64) -> io::Result<()>;
    fn sync(&mut self, file: FileId) -> io::Result<()>;
    fn sync_directory(&mut self) -> io::Result<()>;
    /// Whether a sync waits until the disk has the data. If not, it does nothing, and
    /// there is no use in preparing for it.
    fn waits(&self) -> bool {
        true
    }

    /// Whether a file exists. If that can't be found out, this is true, and
    /// using the file then reports the problem.
    fn exists(&mut self, file: FileId) -> bool;
    fn create_log(&mut self, log: FileId) -> io::Result<()>;
    fn remove_log(&mut self, log: FileId) -> io::Result<()>;
    /// Opens the main file again. Something else can have taken its place since, unless
    /// this holds [`Lock::Gate`] or has the database open.
    fn open_main(&mut self) -> io::Result<()>;
    /// Puts [`FileId::Compact`] in the place of the main file, as one step. This lasts once
    /// the directory has been synced. Nobody else may have the database open. If it fails,
    /// the main file is still the old one.
    fn replace_main(&mut self) -> io::Result<()>;
    /// Removes [`FileId::Compact`], if there is one. If it can't be removed, it only takes
    /// up space.
    fn remove_compact(&mut self);
    /// Lets the same people use a new file with the same data, as far as possible.
    fn share(&mut self, file: &File);
    /// Where a file is, for error messages.
    fn name(&self, file: FileId) -> String;

    /// The numbers of the sessions that have a temporary file. Any that can't be
    /// found out are left out.
    fn temporary_files(&mut self) -> Vec<usize>;
    /// Removes the temporary file of a session, if there is one. Its lock has to
    /// be held. A file that can't be removed only takes up space.
    fn remove_temporary(&mut self, session: usize);

    /// Opens the lock folder, and creates it if necessary. This and
    /// [`Lock::Gate`] come before anything else.
    fn open_folder(&mut self) -> io::Result<()>;
    /// Whether the folder that was opened is still the one that others find.
    /// Only whoever holds [`Lock::Gate`] may remove it.
    fn folder_is_current(&mut self) -> io::Result<bool>;
    /// Removes the folder, if nothing else is in it. To be called by the last
    /// session, which holds [`Lock::Gate`], and which then has no locks left.
    /// A folder that can't be removed does no harm.
    fn remove_folder(&mut self);

    /// Takes a lock, and waits for it if necessary. A session must not take a
    /// lock that it has.
    fn lock(&mut self, lock: Lock, kind: LockKind) -> io::Result<()>;
    /// Closes a file in the lock folder. It is opened again when needed.
    fn close(&mut self, file: FileId);

    /// Takes a lock if that is possible at once.
    fn try_lock(&mut self, lock: Lock, kind: LockKind) -> io::Result<bool>;
    /// Releases a lock. The system releases those of a session that ends.
    fn unlock(&mut self, lock: Lock);

    /// The time since some moment in the past.
    fn now(&mut self) -> Duration;
    fn sleep(&mut self, time: Duration);
}

/// Files in the file system.
pub struct RealDisk {
    main: File,
    /// The main file's path, with symbolic links resolved, so that they lead
    /// to the same logs. Files with several hard links are refused.
    path: PathBuf,
    /// Whether to create the main file if it is missing.
    creates: bool,
    log: LogFile,
    log2: LogFile,
    folder: PathBuf,
    /// The files in the folder that have been used, other than locks.
    files: Vec<(FileId, File)>,
    /// The files of the locks that have been used.
    locks: Vec<(Lock, File)>,
    opened: Instant,
    /// Whether a sync waits until the disk has the data. If not, it does nothing.
    waits: bool,
}

struct LogFile {
    /// `None` if the file hasn't been opened, or doesn't exist.
    file: Option<File>,
    path: PathBuf,
}

impl LogFile {
    /// Opens the file if it exists and hasn't been opened. Another session may
    /// have created it. It stays the same file until the last session ends.
    fn open(&mut self) -> io::Result<Option<&mut File>> {
        if self.file.is_none() {
            let result = OpenOptions::new().read(true).write(true).open(&self.path);
            match result {
                Ok(file) => self.file = Some(file),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(self.file.as_mut())
    }
}

fn open_main(path: &Path, creates: bool) -> io::Result<File> {
    let main = OpenOptions::new()
        .read(true)
        .write(true)
        .create(creates)
        .truncate(false)
        .open(path)?;
    check_links(&main)?;
    Ok(main)
}

/// Every statement reads something from the lock folder, so it makes a difference that this
/// needs only one system call on Unix.
#[cfg(unix)]
pub fn read_at(file: &mut File, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(file, buffer, offset)
}

#[cfg(unix)]
fn write_at(file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(file, bytes, offset)
}

#[cfg(not(unix))]
pub fn read_at(file: &mut File, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
    io::Seek::seek(file, io::SeekFrom::Start(offset))?;
    file.read_exact(buffer)
}

#[cfg(not(unix))]
fn write_at(file: &mut File, offset: u64, bytes: &[u8]) -> io::Result<()> {
    io::Seek::seek(file, io::SeekFrom::Start(offset))?;
    io::Write::write_all(file, bytes)
}

/// Lets the same people use a new file as the main one.
pub fn share(file: &File, main: &File) {
    #[cfg(unix)]
    share_like(file, main, 0);
    #[cfg(not(unix))]
    let _ = (file, main);
}

/// The path of a file that belongs to the database at `path`.
pub fn with_ending(path: &Path, ending: &str) -> PathBuf {
    let mut path = OsString::from(path);
    path.push(ending);
    path.into()
}

impl RealDisk {
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<RealDisk> {
        RealDisk::open_or_create(path, true)
    }

    /// Opens a database's files. The main one has to exist, unless this `creates` it.
    pub fn open_or_create(path: &Path, creates: bool) -> Result<RealDisk> {
        let main = open_main(path, creates)?;
        let path = path.canonicalize()?;
        let log = |ending| LogFile {
            file: None,
            path: with_ending(&path, ending),
        };
        Ok(RealDisk {
            main,
            log: log("-log"),
            log2: log("-log2"),
            folder: with_ending(&path, "-lock"),
            files: Vec::new(),
            locks: Vec::new(),
            opened: Instant::now(),
            path,
            creates,
            waits: true,
        })
    }

    /// Whether to wait until the disk has what is synced. Without that, a power failure
    /// can lose or damage what this has written.
    pub fn set_waits(&mut self, waits: bool) {
        self.waits = waits;
    }

    #[cfg(unix)]
    fn open_directory(&self) -> io::Result<File> {
        let directory = self.path.parent().unwrap_or(&self.path);
        File::open(directory).map_err(|e| {
            let message = format!(
                "can't read the directory {}, which is needed to make changes durable: {e}",
                directory.display()
            );
            io::Error::new(e.kind(), message)
        })
    }

    fn file(&mut self, file: FileId) -> io::Result<&mut File> {
        let log = match file {
            FileId::Main => return Ok(&mut self.main),
            FileId::Log => &mut self.log,
            FileId::Log2 => &mut self.log2,
            FileId::State | FileId::Claims(_) | FileId::Temporary(_) | FileId::Compact => {
                let index = match self.files.iter().position(|(id, _)| *id == file) {
                    Some(index) => index,
                    None => {
                        let opened = self.open_data(file)?;
                        self.files.push((file, opened));
                        self.files.len() - 1
                    }
                };
                return Ok(&mut self.files[index].1);
            }
        };
        let name = log.path.display().to_string();
        log.open()?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("the log {name} is missing"),
            )
        })
    }

    /// Opens a file in the lock folder, and creates it if necessary.
    fn open_in_folder(&self, name: &str) -> io::Result<File> {
        let path = self.folder.join(name);
        let mut options = OpenOptions::new();
        options.read(true).write(true);
        // Keeps others from removing the file while this is open. Unix has no
        // such option, and looks at which file it is instead.
        #[cfg(windows)]
        if name == Lock::Gate.name() {
            const FILE_SHARE_READ_AND_WRITE: u32 = 1 | 2;
            std::os::windows::fs::OpenOptionsExt::share_mode(
                &mut options,
                FILE_SHARE_READ_AND_WRITE,
            );
        }
        // A link could lead to somebody else's file, and would be followed.
        let refuse_link = |file| match fs::symlink_metadata(&path) {
            Ok(found) if !found.is_file() => Err(not_ours(&path)),
            _ => Ok(file),
        };
        match options.open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            result => return result.and_then(refuse_link),
        }
        let mut new = options.clone();
        new.create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut new, 0o600);
        match new.open(&path) {
            Ok(file) => {
                #[cfg(unix)]
                {
                    // The compact copy takes the place of the main file.
                    let is_copy = name == folder_file(FileId::Compact).0;
                    share_like(&file, &self.main, if is_copy { 0 } else { 0o600 });
                }
                Ok(file)
            }
            // Another session was faster, or this is a link to nowhere.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => match options.open(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    match fs::symlink_metadata(&path) {
                        Ok(found) if !found.is_file() => Err(not_ours(&path)),
                        _ => Err(e),
                    }
                }
                result => result.and_then(refuse_link),
            },
            Err(e) => Err(e),
        }
    }

    /// Opens a file with data in the folder, and makes sure that it is ours.
    fn open_data(&self, id: FileId) -> io::Result<File> {
        let (name, magic) = folder_file(id);
        let file = self.open_in_folder(&name)?;
        if !starts_with(&file, magic)? {
            return Err(not_ours(&self.folder.join(name)));
        }
        Ok(file)
    }

    /// Closes the file of a session's lock, which isn't held. There can be many
    /// of these, and each session looks at those of others.
    fn close_session_lock(&mut self, lock: Lock) {
        if let Lock::Session(_) = lock {
            self.locks.retain(|(other, _)| *other != lock);
        }
    }

    /// Removes a file with data from the folder, if it is ours. Returns
    /// whether there was one.
    fn remove_data(&self, id: FileId) -> bool {
        let (name, magic) = folder_file(id);
        let path = self.folder.join(name);
        // Opening something else, such as a named pipe, could take for ever.
        if !fs::symlink_metadata(&path).is_ok_and(|file| file.is_file()) {
            return false;
        }
        let is_ours = File::open(&path).and_then(|file| starts_with(&file, magic));
        is_ours.unwrap_or(false) && fs::remove_file(path).is_ok()
    }

    /// The numbers of the sessions that have a file whose name starts with this.
    fn sessions_with(&self, start: &str) -> Vec<usize> {
        let Ok(files) = fs::read_dir(&self.folder) else {
            return Vec::new();
        };
        let names = files.filter_map(|file| file.ok()?.file_name().into_string().ok());
        let numbers = names.filter_map(|name| {
            let number: usize = name.strip_prefix(start)?.parse().ok()?;
            number.checked_sub(1)
        });
        numbers.collect()
    }

    /// The file of a lock, opened if it hasn't been yet.
    fn lock_handle(&mut self, lock: Lock) -> io::Result<&File> {
        if lock == Lock::Main {
            return Ok(&self.main);
        }
        let index = match self.locks.iter().position(|(other, _)| *other == lock) {
            Some(index) => index,
            None => {
                let file = self.open_in_folder(&lock.name())?;
                self.locks.push((lock, file));
                self.locks.len() - 1
            }
        };
        Ok(&self.locks[index].1)
    }

    /// A log's file. Only for logs.
    fn log_file(&mut self, log: FileId) -> io::Result<&mut LogFile> {
        match log {
            FileId::Log => Ok(&mut self.log),
            FileId::Log2 => Ok(&mut self.log2),
            _ => Err(io::Error::other("this file is not a log")),
        }
    }
}

/// Whether an open file or folder is what is at this path, and not something
/// that a symbolic link there leads to.
#[cfg(unix)]
fn is_at(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(ours), Ok(found)) = (file.metadata(), fs::symlink_metadata(path)) else {
        return false;
    };
    (ours.dev(), ours.ino()) == (found.dev(), found.ino())
}

/// For something in the place of the lock folder or of a file in it.
fn not_ours(path: &Path) -> io::Error {
    io::Error::other(format!(
        "{} is not TradewindDB's, but has the name of something that it needs while the \
         database is open; move it away",
        path.display()
    ))
}

/// The name of a file with data in the lock folder, and its magic bytes.
fn folder_file(id: FileId) -> (String, &'static [u8; 8]) {
    match id {
        FileId::State => ("state".into(), state::MAGIC),
        FileId::Claims(session) => (format!("claims-{}", session + 1), claims::MAGIC),
        FileId::Temporary(session) => (format!("temporary-{}", session + 1), temporary::MAGIC),
        FileId::Compact => ("compact".into(), pager::MAGIC),
        _ => unreachable!("this file isn't in the folder"),
    }
}

/// Whether a file starts with these bytes, or could do so if it had been
/// finished.
fn starts_with(file: &File, magic: &[u8; 8]) -> io::Result<bool> {
    let mut start = Vec::new();
    file.take(8).read_to_end(&mut start)?;
    Ok(magic.starts_with(&start) || start.iter().all(|&byte| byte == 0))
}

/// Repeats a call that a signal interrupted.
fn retry(mut call: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    loop {
        match call() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            result => return result,
        }
    }
}

/// Gives the log the owner, group and permissions of the main file, because
/// it has the same data. Until then, only its owner can use it.
///
/// Usually only an administrator can change the owner. If the group can't be
/// changed either, the log stays private, rather than being open to a group
/// that the main file isn't open to.
///
/// The lock folder and the files in it are treated in the same way. Whoever
/// may read the main file has to be able to enter the folder.
///
/// These get at least the permissions `least`. The main file can have been made read-only
/// since it was opened, and its owner may still have to open the others again.
#[cfg(unix)]
fn share_like(log: &File, main: &File, least: u32) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::{MetadataExt, fchown};
    let (Ok(ours), Ok(theirs)) = (log.metadata(), main.metadata()) else {
        return;
    };
    let mut group_matches = ours.gid() == theirs.gid();
    if ours.uid() != theirs.uid() && fchown(log, Some(theirs.uid()), Some(theirs.gid())).is_ok() {
        group_matches = true;
    }
    if group_matches || fchown(log, None, Some(theirs.gid())).is_ok() {
        // If this fails, the log just stays private.
        let mut mode = (theirs.permissions().mode() & 0o777) | least;
        if ours.is_dir() {
            mode |= (mode & 0o444) >> 2;
        }
        let _ = log.set_permissions(PermissionsExt::from_mode(mode));
    }
}

/// Refuses a file that has several names through hard links. Each name would
/// lead to a different log, so changes in one of them could be missed.
#[cfg(unix)]
pub fn check_links(main: &File) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    if main.metadata()?.nlink() > 1 {
        return Err(io::Error::other(
            "the database file has more than one name (hard link), which isn't supported",
        ));
    }
    Ok(())
}

/// The standard library only tells the number of hard links on Unix.
#[cfg(not(unix))]
pub fn check_links(_: &File) -> io::Result<()> {
    Ok(())
}

impl Disk for RealDisk {
    fn length(&mut self, file: FileId) -> io::Result<u64> {
        if !self.exists(file) {
            return Ok(0);
        }
        Ok(self.file(file)?.metadata()?.len())
    }

    fn read(&mut self, file: FileId, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        read_at(self.file(file)?, offset, buffer)
    }

    fn write(&mut self, file: FileId, offset: u64, bytes: &[u8]) -> io::Result<()> {
        write_at(self.file(file)?, offset, bytes)
    }

    fn truncate(&mut self, file: FileId, length: u64) -> io::Result<()> {
        self.file(file)?.set_len(length)
    }

    fn waits(&self) -> bool {
        self.waits
    }

    fn sync(&mut self, file: FileId) -> io::Result<()> {
        if !self.waits {
            return Ok(());
        }
        let file_handle = self.file(file)?;
        match file {
            FileId::Main | FileId::Compact => file_handle.sync_all(),
            // Leaves out what isn't needed to read the data back, such as
            // when the file was changed. This runs for every commit.
            _ => file_handle.sync_data(),
        }
    }

    #[cfg(unix)]
    fn sync_directory(&mut self) -> io::Result<()> {
        if !self.waits {
            return Ok(());
        }
        match self.open_directory()?.sync_all() {
            // Some file systems have no such operation.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
                ) =>
            {
                Ok(())
            }
            result => result,
        }
    }

    /// Only Unix lets a program sync a directory.
    #[cfg(not(unix))]
    fn sync_directory(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn exists(&mut self, file: FileId) -> bool {
        if let FileId::Claims(_) = file {
            let known = self.files.iter().any(|(id, _)| *id == file);
            let path = self.folder.join(folder_file(file).0);
            return known || path.try_exists().unwrap_or(true);
        }
        match self.log_file(file) {
            // If it can't be opened, something else will report that.
            Ok(log) => !matches!(log.open(), Ok(None)),
            Err(_) => true,
        }
    }

    fn create_log(&mut self, log: FileId) -> io::Result<()> {
        // The directory has to be synced after this. If that isn't going to
        // work, find out before leaving a file behind.
        #[cfg(unix)]
        self.open_directory()?;

        // Fails if there is a file with this name. There was none when the
        // database was opened, so it isn't ours to empty.
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(&self.log_file(log)?.path)?;
        #[cfg(unix)]
        share_like(&file, &self.main, 0o600);
        self.log_file(log)?.file = Some(file);
        Ok(())
    }

    fn remove_log(&mut self, log: FileId) -> io::Result<()> {
        let log = self.log_file(log)?;
        // Closed first, because Windows can't always remove an open file.
        log.file = None;
        std::fs::remove_file(&log.path)
    }

    fn open_main(&mut self) -> io::Result<()> {
        self.main = open_main(&self.path, self.creates)?;
        Ok(())
    }

    fn replace_main(&mut self) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let about = |file: &File| {
                let found = file.metadata()?;
                let mode = found.permissions().mode() & 0o777;
                io::Result::Ok((found.uid(), found.gid(), mode))
            };
            let theirs = about(&self.main)?;
            if about(self.file(FileId::Compact)?)? != theirs {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "can't give the compact copy the same owner, group and permissions as the \
                     database",
                ));
            }
        }
        // It stays open, so that nothing can fail once it has its new name.
        self.file(FileId::Compact)?;
        let path = self.folder.join(folder_file(FileId::Compact).0);
        fs::rename(path, &self.path)?;
        let index = self.files.iter().position(|(id, _)| *id == FileId::Compact);
        self.main = self.files.swap_remove(index.expect("it is open")).1;
        Ok(())
    }

    fn remove_compact(&mut self) {
        // Closed first, because Windows can't always remove an open file.
        self.close(FileId::Compact);
        self.remove_data(FileId::Compact);
    }

    fn share(&mut self, file: &File) {
        share(file, &self.main);
    }

    fn name(&self, file: FileId) -> String {
        let path = match file {
            FileId::Main => &self.path,
            FileId::Log => &self.log.path,
            FileId::Log2 => &self.log2.path,
            FileId::State | FileId::Claims(_) | FileId::Temporary(_) | FileId::Compact => {
                &self.folder
            }
        };
        path.display().to_string()
    }

    fn temporary_files(&mut self) -> Vec<usize> {
        self.sessions_with("temporary-")
    }

    fn remove_temporary(&mut self, session: usize) {
        // Closed first, because Windows can't always remove an open file.
        self.close(FileId::Temporary(session));
        self.remove_data(FileId::Temporary(session));
    }

    fn open_folder(&mut self) -> io::Result<()> {
        let mut attempts = 0;
        // Whether an error may only mean that another session is removing the
        // folder right now. macOS then calls the arguments invalid. In case it
        // has another reason for that, this doesn't go on for ever.
        let mut is_being_removed = |e: &io::Error| {
            let possible = cfg!(target_os = "macos") && e.kind() == io::ErrorKind::InvalidInput;
            attempts += u32::from(possible);
            if possible && attempts < 200 {
                std::thread::sleep(Duration::from_millis(1));
                return true;
            }
            false
        };
        loop {
            self.files.clear();
            self.locks.clear();
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            match builder.create(&self.folder) {
                Ok(()) => {
                    #[cfg(unix)]
                    if let Ok(folder) = File::open(&self.folder)
                        && is_at(&folder, &self.folder)
                    {
                        share_like(&folder, &self.main, 0o700);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    match fs::symlink_metadata(&self.folder) {
                        Ok(found) if !found.is_dir() => return Err(not_ours(&self.folder)),
                        _ => {}
                    }
                }
                Err(e) if is_being_removed(&e) => continue,
                Err(e) => {
                    let message = format!(
                        "can't create the folder {}, which is needed while the database is open: {e}",
                        self.folder.display()
                    );
                    return Err(io::Error::new(e.kind(), message));
                }
            }
            match self.lock_handle(Lock::Gate) {
                Ok(_) => return Ok(()),
                // The last session to close has just removed it.
                Err(e) if e.kind() == io::ErrorKind::NotFound || is_being_removed(&e) => {}
                Err(e) => {
                    let message = format!("can't use the folder {}: {e}", self.folder.display());
                    return Err(io::Error::new(e.kind(), message));
                }
            }
        }
    }

    #[cfg(unix)]
    fn folder_is_current(&mut self) -> io::Result<bool> {
        use std::os::unix::fs::MetadataExt;
        let path = self.folder.join(Lock::Gate.name());
        let ours = self.lock_handle(Lock::Gate)?.metadata()?;
        match fs::metadata(path) {
            Ok(found) => Ok((found.dev(), found.ino()) == (ours.dev(), ours.ino())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The way the gate is opened prevents its removal.
    #[cfg(not(unix))]
    fn folder_is_current(&mut self) -> io::Result<bool> {
        Ok(true)
    }

    fn remove_folder(&mut self) {
        // Closed first, because Windows can't always remove an open file.
        self.files.clear();
        let gate = self.locks.iter().position(|(lock, _)| *lock == Lock::Gate);
        let gate = gate.map(|index| self.locks.swap_remove(index));
        self.locks.clear();
        self.remove_data(FileId::State);
        self.remove_data(FileId::Compact);
        for session in self.sessions_with("temporary-") {
            self.remove_data(FileId::Temporary(session));
        }
        for session in self.sessions_with("claims-") {
            self.remove_data(FileId::Claims(session));
        }
        let sessions = self.sessions_with("session-").into_iter();
        let sessions: Vec<_> = sessions.map(Lock::Session).collect();
        for lock in LOCKS.iter().chain(&sessions) {
            // These never have anything in them.
            let path = self.folder.join(lock.name());
            if fs::symlink_metadata(&path).is_ok_and(|file| file.is_file() && file.len() == 0) {
                let _ = fs::remove_file(path);
            }
        }
        // The gate goes last. On Unix it stays locked until then. On Windows
        // this fails if another session has opened it in the meantime.
        if cfg!(unix) {
            let _ = fs::remove_file(self.folder.join(Lock::Gate.name()));
            let _ = fs::remove_dir(&self.folder);
            drop(gate);
        } else {
            drop(gate);
            if fs::remove_file(self.folder.join(Lock::Gate.name())).is_ok() {
                let _ = fs::remove_dir(&self.folder);
            }
        }
    }

    fn close(&mut self, file: FileId) {
        self.files.retain(|(other, _)| *other != file);
    }

    fn lock(&mut self, lock: Lock, kind: LockKind) -> io::Result<()> {
        let file = self.lock_handle(lock)?;
        retry(|| match kind {
            LockKind::Shared => file.lock_shared(),
            LockKind::Exclusive => file.lock(),
        })
    }

    fn try_lock(&mut self, lock: Lock, kind: LockKind) -> io::Result<bool> {
        let file = self.lock_handle(lock)?;
        let mut free = true;
        retry(|| {
            let result = match kind {
                LockKind::Shared => file.try_lock_shared(),
                LockKind::Exclusive => file.try_lock(),
            };
            match result {
                Ok(()) => Ok(()),
                Err(TryLockError::WouldBlock) => {
                    free = false;
                    Ok(())
                }
                Err(TryLockError::Error(e)) => Err(e),
            }
        })?;
        if !free {
            self.close_session_lock(lock);
        }
        Ok(free)
    }

    fn unlock(&mut self, lock: Lock) {
        if lock == Lock::Main {
            let _ = self.main.unlock();
        } else {
            // Closing the file releases the lock in any case.
            self.locks
                .retain(|(other, file)| *other != lock || file.unlock().is_ok());
            self.close_session_lock(lock);
        }
    }

    fn now(&mut self) -> Duration {
        self.opened.elapsed()
    }

    fn sleep(&mut self, time: Duration) {
        std::thread::sleep(time);
    }
}

#[cfg(all(test, unix))]
#[test]
fn a_link_is_not_what_it_leads_to() {
    let name = format!("tradewind-link-{}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    let link = folder.join("link");
    fs::create_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&folder, &link).unwrap();
    assert!(is_at(&File::open(&folder).unwrap(), &folder));
    assert!(!is_at(&File::open(&link).unwrap(), &link));
    fs::remove_dir_all(&folder).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interrupt::Interrupter;
    use crate::storage::claims::{Claims, Kind};

    /// The others that have the database open could still need them.
    #[cfg(unix)]
    #[test]
    fn a_file_that_becomes_read_only_does_not_lock_its_owner_out() {
        use std::os::unix::fs::PermissionsExt;
        let name = format!("tradewind-fixed-{}.tradewind", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_file(&path);
        let mut disk = RealDisk::open(&path).unwrap();
        fs::set_permissions(&path, PermissionsExt::from_mode(0o444)).unwrap();
        disk.open_folder().unwrap();
        disk.lock(Lock::Gate, LockKind::Exclusive).unwrap();
        disk.create_log(FileId::Log).unwrap();
        disk.write(FileId::Compact, 0, b"a").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let found = [
            mode(&disk.folder),
            mode(&disk.folder.join(Lock::Gate.name())),
            mode(&disk.log.path),
            mode(&disk.folder.join(folder_file(FileId::Compact).0)),
        ];
        disk.remove_log(FileId::Log).unwrap();
        fs::remove_dir_all(&disk.folder).unwrap();
        fs::remove_file(&path).unwrap();
        assert_eq!(found, [0o755, 0o644, 0o644, 0o444]);
    }

    /// Otherwise a session could overlook what others have claimed.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_looked_at_is_not_missing() {
        let name = format!("tradewind-looped-{}.tradewind", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_file(&path);
        let mut disk = RealDisk::open(&path).unwrap();
        disk.open_folder().unwrap();
        assert!(!disk.exists(FileId::Claims(0)));
        // A link to itself can't be followed.
        let claims = disk.folder.join("claims-1");
        std::os::unix::fs::symlink(&claims, &claims).unwrap();
        assert!(disk.exists(FileId::Claims(0)));
        let result = Claims::default().claim(
            &mut disk,
            1,
            Kind::Rows,
            &[1],
            None,
            &Interrupter::default(),
        );
        assert!(result.is_err());
        fs::remove_file(&claims).unwrap();
        disk.remove_folder();
        drop(disk);
        fs::remove_file(&path).unwrap();
    }

    /// Otherwise a program with many sessions would run out of them.
    #[test]
    fn a_session_keeps_few_files_of_others_open() {
        let name = format!("tradewind-files-{}.tradewind", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = fs::remove_file(&path);
        let open = |_| {
            let mut disk = RealDisk::open(&path).unwrap();
            disk.open_folder().unwrap();
            (Claims::default(), disk)
        };
        let mut sessions: Vec<_> = (0..10).map(open).collect();
        for (number, (claims, disk)) in sessions.iter_mut().enumerate() {
            claims
                .claim(
                    disk,
                    1,
                    Kind::Rows,
                    &[number as u64],
                    None,
                    &Interrupter::default(),
                )
                .unwrap();
        }
        for (claims, disk) in &mut sessions {
            let result = claims.claim(
                disk,
                1,
                Kind::Rows,
                &[0, 9],
                Some(Duration::ZERO),
                &Interrupter::default(),
            );
            assert!(result.is_err());
            // Its own file and those of a few others, its number's lock, and those
            // for the gate and for claims.
            assert!(disk.files.len() <= 5, "{}", disk.files.len());
            assert!(disk.locks.len() <= 3, "{}", disk.locks.len());
        }
        let (_, mut last) = sessions.pop().unwrap();
        drop(sessions);
        last.remove_folder();
        assert!(!last.folder.exists());
        drop(last);
        fs::remove_file(&path).unwrap();
    }
}
