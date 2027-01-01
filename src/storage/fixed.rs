//! A database that can't be written, such as one on a read-only file system.
//!
//! There is no lock folder then, so nobody can write it meanwhile. What a session would
//! have in the lock folder is in memory.

use std::collections::HashMap;
use std::fs::{File, TryLockError};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::disk::{Disk, FileId, Lock, LockKind, check_links, read_at, with_ending};
use super::pager::PAGE_SIZE;
use crate::error::{Error, Result};

pub struct FixedDisk {
    /// Locked as long as this is open, as by older versions. Whoever wants to write has to
    /// get this lock first.
    main: File,
    path: PathBuf,
    /// What would be in the lock folder.
    files: HashMap<FileId, Vec<u8>>,
    opened: Instant,
}

impl FixedDisk {
    pub fn open(path: &Path) -> Result<FixedDisk> {
        let path = path.canonicalize()?;
        loop {
            let mut main = File::open(&path)?;
            check_links(&main)?;
            // Before taking the lock, because that could get in the way of whoever is there.
            check_alone(&path)?;
            match main.try_lock_shared() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Err(Error::Locked),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
            // Whoever opens the database makes the folder before taking the lock, so there
            // is nobody if it isn't there now.
            check_alone(&path)?;
            // Compacting can have replaced the file before it was locked. The new one has
            // another id in its header.
            if header(&mut main)? == header(&mut File::open(&path)?)? {
                return Ok(FixedDisk {
                    main,
                    path,
                    files: HashMap::new(),
                    opened: Instant::now(),
                });
            }
        }
    }
}

/// Fails if somebody who can write to the database seems to have it open.
fn check_alone(path: &Path) -> io::Result<()> {
    for ending in ["-lock", "-log", "-log2"] {
        let other = with_ending(path, ending);
        if other.symlink_metadata().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::ReadOnlyFilesystem,
                format!(
                    "this can't write to the database, and {} is there: either something else \
                     has the database open, or it has to be opened once by somebody who can \
                     write to it",
                    other.display()
                ),
            ));
        }
    }
    Ok(())
}

/// The first page, or what there is of it.
fn header(file: &mut File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.seek(SeekFrom::Start(0))?;
    file.take(PAGE_SIZE as u64).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn refused<T>() -> io::Result<T> {
    Err(io::ErrorKind::ReadOnlyFilesystem.into())
}

fn is_in_memory(file: FileId) -> bool {
    match file {
        FileId::Main | FileId::Log | FileId::Log2 | FileId::Compact => false,
        FileId::State | FileId::Claims(_) | FileId::Temporary(_) => true,
    }
}

impl Disk for FixedDisk {
    fn can_write(&self) -> bool {
        false
    }

    fn length(&mut self, file: FileId) -> io::Result<u64> {
        match file {
            FileId::Main => Ok(self.main.metadata()?.len()),
            _ => Ok(self.files.get(&file).map_or(0, |bytes| bytes.len() as u64)),
        }
    }

    fn read(&mut self, file: FileId, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        if file == FileId::Main {
            return read_at(&mut self.main, offset, buffer);
        }
        let start = offset as usize;
        let bytes = self.files.get(&file);
        let bytes = bytes.and_then(|bytes| bytes.get(start..start + buffer.len()));
        buffer.copy_from_slice(bytes.ok_or(io::ErrorKind::UnexpectedEof)?);
        Ok(())
    }

    fn write(&mut self, file: FileId, offset: u64, bytes: &[u8]) -> io::Result<()> {
        if !is_in_memory(file) {
            return refused();
        }
        let content = self.files.entry(file).or_default();
        let (start, end) = (offset as usize, offset as usize + bytes.len());
        if content.len() < end {
            content.resize(end, 0);
        }
        content[start..end].copy_from_slice(bytes);
        Ok(())
    }

    fn truncate(&mut self, file: FileId, length: u64) -> io::Result<()> {
        if !is_in_memory(file) {
            return refused();
        }
        self.files
            .entry(file)
            .or_default()
            .resize(length as usize, 0);
        Ok(())
    }

    fn sync(&mut self, _: FileId) -> io::Result<()> {
        Ok(())
    }

    fn sync_directory(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn exists(&mut self, file: FileId) -> bool {
        file == FileId::Main || self.files.contains_key(&file)
    }

    fn create_log(&mut self, _: FileId) -> io::Result<()> {
        refused()
    }

    fn remove_log(&mut self, _: FileId) -> io::Result<()> {
        refused()
    }

    /// The lock keeps it from being replaced.
    fn open_main(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn replace_main(&mut self) -> io::Result<()> {
        refused()
    }

    fn remove_compact(&mut self) {}

    fn share(&mut self, file: &File) {
        super::disk::share(file, &self.main);
    }

    fn name(&self, _: FileId) -> String {
        self.path.display().to_string()
    }

    fn temporary_files(&mut self) -> Vec<usize> {
        Vec::new()
    }

    fn remove_temporary(&mut self, session: usize) {
        self.files.remove(&FileId::Temporary(session));
    }

    fn open_folder(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn folder_is_current(&mut self) -> io::Result<bool> {
        Ok(true)
    }

    fn remove_folder(&mut self) {
        self.files.clear();
    }

    /// Nobody else can use what these are for.
    fn lock(&mut self, _: Lock, _: LockKind) -> io::Result<()> {
        Ok(())
    }

    fn close(&mut self, _: FileId) {}

    fn try_lock(&mut self, _: Lock, _: LockKind) -> io::Result<bool> {
        Ok(true)
    }

    fn unlock(&mut self, _: Lock) {}

    fn now(&mut self) -> Duration {
        self.opened.elapsed()
    }

    fn sleep(&mut self, time: Duration) {
        std::thread::sleep(time);
    }
}
