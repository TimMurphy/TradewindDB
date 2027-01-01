//! Access to a database's files.
//!
//! The rest of the storage layer goes through the [`Disk`] trait, so that
//! tests can swap the real files for ones that crash or fail on demand.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileId {
    /// The database file itself.
    Main,
    /// The first of the two write-ahead logs, which only exist while they are
    /// needed.
    Log,
    /// The second write-ahead log.
    Log2,
}

/// The logs, which are used in turn.
pub const LOGS: [FileId; 2] = [FileId::Log, FileId::Log2];

/// A database's files, and the directory that they are in.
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

    fn exists(&self, file: FileId) -> bool;
    fn create_log(&mut self, log: FileId) -> io::Result<()>;
    fn remove_log(&mut self, log: FileId) -> io::Result<()>;
    /// Where a file is, for error messages.
    fn name(&self, file: FileId) -> String;
}

/// Files in the file system.
pub struct RealDisk {
    /// Locked for as long as it is open. The lock covers the logs too, whose
    /// names no other database has.
    main: File,
    /// The main file's path, with symbolic links resolved, so that they lead
    /// to the same logs. Files with several hard links are refused.
    path: PathBuf,
    log: LogFile,
    log2: LogFile,
}

struct LogFile {
    /// `None` if the file doesn't exist.
    file: Option<File>,
    path: PathBuf,
}

impl LogFile {
    /// Opens the log of the database at `path` that has this ending, if there
    /// is one.
    fn open(path: &Path, ending: &str) -> io::Result<LogFile> {
        let mut log_path = OsString::from(path);
        log_path.push(ending);
        let path = PathBuf::from(log_path);
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => Some(file),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        Ok(LogFile { file, path })
    }
}

impl RealDisk {
    /// Opens and locks a database's files, creating the main one if needed.
    pub fn open(path: &Path) -> Result<RealDisk> {
        let main = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        main.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => Error::Locked,
            TryLockError::Error(e) => Error::Io(e),
        })?;

        check_links(&main)?;
        let path = path.canonicalize()?;
        Ok(RealDisk {
            main,
            log: LogFile::open(&path, "-log")?,
            log2: LogFile::open(&path, "-log2")?,
            path,
        })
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
        };
        log.file
            .as_mut()
            .ok_or_else(|| io::Error::other("the log is not open"))
    }

    /// A log's file. Only for logs.
    fn log_file(&mut self, log: FileId) -> io::Result<&mut LogFile> {
        match log {
            FileId::Main => Err(io::Error::other("the main file is not a log")),
            FileId::Log => Ok(&mut self.log),
            FileId::Log2 => Ok(&mut self.log2),
        }
    }
}

/// Gives the log the owner, group and permissions of the main file, because
/// it has the same data. Until then, only its owner can use it.
///
/// Usually only an administrator can change the owner. If the group can't be
/// changed either, the log stays private, rather than being open to a group
/// that the main file isn't open to.
#[cfg(unix)]
fn share_like(log: &File, main: &File) {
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
        let _ = log.set_permissions(theirs.permissions());
    }
}

/// Refuses a file that has several names through hard links. Each name would
/// lead to a different log, so changes in one of them could be missed.
#[cfg(unix)]
fn check_links(main: &File) -> io::Result<()> {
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
fn check_links(_: &File) -> io::Result<()> {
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
        let file = self.file(file)?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(buffer)
    }

    fn write(&mut self, file: FileId, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let file = self.file(file)?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(bytes)
    }

    fn truncate(&mut self, file: FileId, length: u64) -> io::Result<()> {
        self.file(file)?.set_len(length)
    }

    fn sync(&mut self, file: FileId) -> io::Result<()> {
        let file_handle = self.file(file)?;
        match file {
            FileId::Main => file_handle.sync_all(),
            // Leaves out what isn't needed to read the data back, such as
            // when the file was changed. This runs for every commit.
            FileId::Log | FileId::Log2 => file_handle.sync_data(),
        }
    }

    #[cfg(unix)]
    fn sync_directory(&mut self) -> io::Result<()> {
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

    fn exists(&self, file: FileId) -> bool {
        match file {
            FileId::Main => true,
            FileId::Log => self.log.file.is_some(),
            FileId::Log2 => self.log2.file.is_some(),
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
        share_like(&file, &self.main);
        self.log_file(log)?.file = Some(file);
        Ok(())
    }

    fn remove_log(&mut self, log: FileId) -> io::Result<()> {
        let log = self.log_file(log)?;
        // Closed first, because Windows can't always remove an open file.
        log.file = None;
        std::fs::remove_file(&log.path)
    }

    fn name(&self, file: FileId) -> String {
        let path = match file {
            FileId::Main => &self.path,
            FileId::Log => &self.log.path,
            FileId::Log2 => &self.log2.path,
        };
        path.display().to_string()
    }
}
