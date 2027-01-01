//! Keeps data on disk that doesn't fit in memory while a statement runs.
//!
//! Each session has at most one file for this, in the lock folder. It is made
//! of blocks, which are used again once they have been read. The file is removed
//! when the statement ends. If the session was killed before that, the next one
//! to open the database removes it.

use std::io;

use super::checksum::crc32c;
use super::claims::Claims;
use super::disk::{Disk, FileId, Lock, LockKind};
use crate::error::{Error, Result};

pub const MAGIC: &[u8; 8] = b"TRADEWTM";

/// A block that has been written. It is only known here what is in it, and
/// nothing in the file has to survive.
#[derive(Debug)]
pub struct Block {
    number: u64,
    length: usize,
    checksum: u32,
}

/// The file of this session, which exists from the first block on.
pub struct Temporary {
    session: usize,
    block_size: usize,
    /// The number of the first block that has never been used.
    end: u64,
    /// Blocks before that which can be used again.
    free: Vec<u64>,
}

impl Temporary {
    pub fn new(disk: &mut dyn Disk, claims: &mut Claims, block_size: usize) -> Result<Temporary> {
        let session = claims.session(disk)?;
        let file = Temporary {
            session,
            block_size,
            end: 0,
            free: Vec::new(),
        };
        let written = disk.write(FileId::Temporary(session), 0, MAGIC);
        written.map_err(|e| file.error(disk, e))?;
        Ok(file)
    }

    pub fn remove(self, disk: &mut dyn Disk) {
        disk.remove_temporary(self.session);
    }

    fn offset(&self, number: u64) -> u64 {
        (MAGIC.len() as u64) + number * self.block_size as u64
    }

    /// Writes at most as many bytes as fit in a block.
    pub fn write(&mut self, disk: &mut dyn Disk, bytes: &[u8]) -> Result<Block> {
        assert!(
            bytes.len() <= self.block_size,
            "this is too much for a block"
        );
        let number = self.free.pop().unwrap_or_else(|| {
            self.end += 1;
            self.end - 1
        });
        let written = disk.write(FileId::Temporary(self.session), self.offset(number), bytes);
        written.map_err(|e| self.error(disk, e))?;
        Ok(Block {
            number,
            length: bytes.len(),
            checksum: crc32c(&[bytes]),
        })
    }

    /// Adds what is in a block to `bytes`, and frees the block.
    pub fn read(&mut self, disk: &mut dyn Disk, block: Block, bytes: &mut Vec<u8>) -> Result<()> {
        let start = bytes.len();
        bytes.resize(start + block.length, 0);
        let offset = self.offset(block.number);
        let read = disk.read(FileId::Temporary(self.session), offset, &mut bytes[start..]);
        read.map_err(|e| self.error(disk, e))?;
        if crc32c(&[&bytes[start..]]) != block.checksum {
            let damaged = io::Error::other("the file has been changed or damaged");
            return Err(self.error(disk, damaged));
        }
        self.free.push(block.number);
        Ok(())
    }

    /// Says which file this is about. A full disk would be confusing otherwise,
    /// because a query doesn't look like something that needs space.
    fn error(&self, disk: &dyn Disk, e: io::Error) -> Error {
        let folder = disk.name(FileId::Temporary(self.session));
        let message = format!("can't use a temporary file in {folder}: {e}");
        Error::Io(io::Error::new(e.kind(), message))
    }
}

/// Removes the files of sessions that were killed. If that isn't possible, they
/// only take up space.
pub fn remove_abandoned(disk: &mut dyn Disk) {
    let sessions = disk.temporary_files();
    // Nobody gets a number while this is locked, or takes this for a session.
    if sessions.is_empty() || disk.lock(Lock::Claims, LockKind::Exclusive).is_err() {
        return;
    }
    for session in sessions {
        let lock = Lock::Session(session);
        if disk.try_lock(lock, LockKind::Exclusive).unwrap_or(false) {
            disk.remove_temporary(session);
            disk.unlock(lock);
        }
    }
    disk.unlock(Lock::Claims);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;
    use crate::storage::disk::RealDisk;
    use crate::storage::pager::Pager;
    use crate::testing::sim_disk::{Fault, SimDisk};

    /// Only once there is a database can it be open more than once.
    fn create(disk: impl Disk + 'static) {
        let mut db = Database::open_on(Box::new(disk)).unwrap();
        db.execute("CREATE TABLE t (a INTEGER)").unwrap();
    }

    #[test]
    fn blocks_are_used_again() {
        let disk = SimDisk::new();
        let mut pager = Pager::open(Box::new(disk.clone())).unwrap();
        pager.set_memory(1);
        let first = pager.write_block(&[1; 64]).unwrap();
        let second = pager.write_block(&[2; 10]).unwrap();
        let mut bytes = vec![0];
        pager.read_block(first, &mut bytes).unwrap();
        assert_eq!(bytes[..], [&[0][..], &[1; 64]].concat());
        let third = pager.write_block(&[3; 64]).unwrap();
        assert_eq!((second.number, third.number), (1, 0));
        // A block that was overwritten is noticed.
        let wrong = Block {
            number: 0,
            ..second
        };
        let result = pager.read_block(wrong, &mut bytes);
        assert!(matches!(result, Err(Error::Io(_))), "{result:?}");
    }

    /// Whoever opens a database next removes what a killed program left, but
    /// not what somebody still uses.
    #[test]
    fn files_of_killed_programs_are_removed() {
        let disk = SimDisk::new();
        create(disk.clone());
        let handles: Vec<_> = (0..3).map(|_| disk.program(None)).collect();
        let open = |disk: &SimDisk| Pager::open(Box::new(disk.clone())).unwrap();
        let mut pagers: Vec<_> = handles.iter().map(open).collect();
        for pager in &mut pagers {
            pager.write_block(&[1]).unwrap();
        }
        assert_eq!(disk.sessions_with_temporary_files(), [0, 1, 2]);
        disk.set_fault(disk.operations(), Fault::Kill);
        assert!(pagers[1].write_block(&[1]).is_err());
        assert!(handles[1].killed());
        drop(open(&disk));
        assert_eq!(disk.sessions_with_temporary_files(), [0, 2]);

        // The next to use the number begins again.
        let mut next = open(&disk);
        let block = next.write_block(&[5]).unwrap();
        assert_eq!(disk.sessions_with_temporary_files(), [0, 1, 2]);
        let mut bytes = Vec::new();
        next.read_block(block, &mut bytes).unwrap();
        assert_eq!(bytes, [5]);
        next.end();
        assert_eq!(disk.sessions_with_temporary_files(), [0, 2]);
        drop((pagers, next));
        assert!(!disk.has_folder());
    }

    /// The number can go to a session that has been open all along.
    #[test]
    fn a_new_number_has_no_file_yet() {
        let disk = SimDisk::new();
        create(disk.clone());
        let mut other = Database::open_on(Box::new(disk.program(None))).unwrap();
        let killed = disk.program(None);
        let mut pager = Pager::open(Box::new(killed.clone())).unwrap();
        pager.write_block(&[1]).unwrap();
        disk.set_fault(disk.operations(), Fault::Kill);
        assert!(pager.write_block(&[1]).is_err());
        assert_eq!(disk.sessions_with_temporary_files(), [0]);
        other.execute("CREATE TABLE u (a INTEGER)").unwrap();
        assert!(disk.sessions_with_temporary_files().is_empty());
    }

    /// The same with files, which also have to be recognized.
    #[test]
    fn only_files_of_the_engine_are_removed() {
        let name = format!("tradewind-temporary-{}.tradewind", std::process::id());
        let path = std::env::temp_dir().join(name);
        let folder = path.with_extension("tradewind-lock");
        let open = || Pager::open(Box::new(RealDisk::open(&path).unwrap())).unwrap();
        create(RealDisk::open(&path).unwrap());
        let mut first = open();
        let block = first.write_block(b"ours").unwrap();
        // Two files that look like those of killed programs, with a gap before
        // them. One of them belongs to somebody else.
        std::fs::write(folder.join("temporary-7"), [&MAGIC[..], b"rest"].concat()).unwrap();
        std::fs::write(folder.join("temporary-8"), b"something else").unwrap();
        drop(open());
        let exists = |name: &str| folder.join(name).exists();
        assert!(exists("temporary-1") && !exists("temporary-7") && exists("temporary-8"));
        let mut bytes = Vec::new();
        first.read_block(block, &mut bytes).unwrap();
        assert_eq!(bytes, b"ours");
        first.end();
        assert!(!exists("temporary-1"));
        std::fs::remove_file(folder.join("temporary-8")).unwrap();
        drop(first);
        assert!(!folder.exists());
        std::fs::remove_file(path).unwrap();
    }
}
