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
    /// The write-ahead log, which only exists while it is needed.
    Log,
}

/// A database's files, and the directory that they are in.
///
/// Nothing is certain to survive a crash until it has been synced: a file's
/// content by [`Disk::sync`], and its existence by [`Disk::sync_directory`].
pub trait Disk: Send + Sync {
    /// The length of a file, or 0 if the log doesn't exist.
    fn length(&mut self, file: FileId) -> io::Result<u64>;
    fn read(&mut self, file: FileId, offset: u64, buffer: &mut [u8]) -> io::Result<()>;
    /// Writes all of `bytes`, making the file longer if necessary.
    fn write(&mut self, file: FileId, offset: u64, bytes: &[u8]) -> io::Result<()>;
    fn truncate(&mut self, file: FileId, length: u64) -> io::Result<()>;
    fn sync(&mut self, file: FileId) -> io::Result<()>;
    fn sync_directory(&mut self) -> io::Result<()>;

    fn log_exists(&self) -> bool;
    fn create_log(&mut self) -> io::Result<()>;
    fn remove_log(&mut self) -> io::Result<()>;
    /// Where the log is, for error messages.
    fn log_name(&self) -> String;
}

/// Files in the file system.
pub struct RealDisk {
    /// Locked for as long as it is open. The lock covers the log too, whose
    /// name no other database has.
    main: File,
    /// The main file's path, with symbolic links resolved, so that every way
    /// of naming a database leads to the same log.
    path: PathBuf,
    log: Option<File>,
    log_path: PathBuf,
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

        let path = path.canonicalize()?;
        let mut log_path = OsString::from(&path);
        log_path.push("-log");
        let log_path = PathBuf::from(log_path);
        let log = match OpenOptions::new().read(true).write(true).open(&log_path) {
            Ok(log) => Some(log),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        Ok(RealDisk {
            main,
            path,
            log,
            log_path,
        })
    }

    fn file(&mut self, file: FileId) -> io::Result<&mut File> {
        match file {
            FileId::Main => Ok(&mut self.main),
            FileId::Log => self
                .log
                .as_mut()
                .ok_or_else(|| io::Error::other("the log is not open")),
        }
    }
}

impl Disk for RealDisk {
    fn length(&mut self, file: FileId) -> io::Result<u64> {
        if file == FileId::Log && self.log.is_none() {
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
            FileId::Log => file_handle.sync_data(),
        }
    }

    #[cfg(unix)]
    fn sync_directory(&mut self) -> io::Result<()> {
        let Some(directory) = self.path.parent() else {
            return Ok(());
        };
        match File::open(directory)?.sync_all() {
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

    fn log_exists(&self) -> bool {
        self.log.is_some()
    }

    fn create_log(&mut self) -> io::Result<()> {
        // Fails if there is a file with this name. There was none when the
        // database was opened, so it isn't ours to empty.
        let log = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&self.log_path)?;
        self.log = Some(log);
        Ok(())
    }

    fn remove_log(&mut self) -> io::Result<()> {
        // Closed first, because Windows can't always remove an open file.
        self.log = None;
        std::fs::remove_file(&self.log_path)
    }

    fn log_name(&self) -> String {
        self.log_path.display().to_string()
    }
}
