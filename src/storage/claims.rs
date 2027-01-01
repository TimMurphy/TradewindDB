//! Keeps transactions from changing the same row at the same time.
//!
//! Before a transaction changes a row, it claims it, and keeps the claim until
//! it ends. Each session that has changed anything has a file in the lock
//! folder with its transaction's claims, and holds a lock for as long as it
//! exists. If that lock is free, the session was closed or killed, and its
//! claims don't count.
//!
//! A file starts with a header of five `u64`s: magic bytes, the number of the
//! session's transaction, the number of its claims, and which session's
//! transaction it waits for: that session's number plus 1, or 0 for none, and
//! the transaction's number. Each claim follows as two `u64`s, for the table's
//! root page and the row's key. The files are only used by whoever holds
//! [`Lock::Claims`].

use std::collections::HashSet;
use std::io;
use std::time::Duration;

use super::disk::{Disk, FileId, Lock, LockKind};
use super::pager::PageNo;
use crate::error::{Error, Result};

pub const MAGIC: &[u8; 8] = b"TRADEWCL";
const HEADER: usize = 40;
const ENTRY: usize = 16;

/// How long to wait before looking again whether a row is free. It doubles
/// each time.
const MIN_PAUSE: Duration = Duration::from_millis(1);
const MAX_PAUSE: Duration = Duration::from_millis(50);

/// How many claims a file keeps space for when a transaction ends.
const KEPT_ENTRIES: usize = 4096;

/// A table's root page, and the key of a row.
type Claim = (PageNo, u64);

/// A session's transaction: the session's number and its own.
type Transaction = (usize, u64);

/// What is known of another session.
#[derive(Default)]
struct Session {
    transaction: u64,
    /// How many of its claims have been read.
    count: u64,
    /// These claims. Somebody else can have the same one if this session is
    /// gone, so they have to be kept apart.
    claims: HashSet<Claim>,
    waits_for: Option<Transaction>,
}

enum Attempt {
    Done,
    /// Somebody else has one of the rows.
    Taken,
    /// Waiting would never end.
    Deadlock,
}

#[derive(Default)]
pub struct Claims {
    /// This session's number, once it has claimed anything.
    session: Option<usize>,
    transaction: u64,
    mine: HashSet<Claim>,
    /// Whether the file says that this waits for somebody.
    waiting: bool,
    /// By number. This session's own place isn't used.
    sessions: Vec<Session>,
}

impl Claims {
    /// Claims rows of a table for the current transaction. Waits while other
    /// transactions have any of them, until the deadline if there is one.
    /// Returns the rows that weren't claimed yet.
    pub fn claim(
        &mut self,
        disk: &mut dyn Disk,
        table: PageNo,
        keys: &[u64],
        deadline: Option<Duration>,
    ) -> Result<Vec<u64>> {
        let unclaimed = |key: &&u64| !self.mine.contains(&(table, **key));
        let new: Vec<u64> = keys.iter().filter(unclaimed).copied().collect();
        if new.is_empty() {
            return Ok(new);
        }
        let mut pause = MIN_PAUSE;
        loop {
            disk.lock(Lock::Claims, LockKind::Exclusive)?;
            let result = self.attempt(disk, table, &new);
            disk.unlock(Lock::Claims);
            match result? {
                Attempt::Done => return Ok(new),
                Attempt::Deadlock => {
                    return Err(Error::Conflict(
                        "transactions were waiting for each other".into(),
                    ));
                }
                Attempt::Taken => {}
            }
            let mut time = pause;
            if let Some(deadline) = deadline {
                let left = deadline.saturating_sub(disk.now());
                if left.is_zero() {
                    return Err(Error::Timeout);
                }
                time = time.min(left);
            }
            disk.sleep(time);
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }

    /// Claims all of the rows or none.
    fn attempt(&mut self, disk: &mut dyn Disk, table: PageNo, keys: &[u64]) -> io::Result<Attempt> {
        let session = self.join(disk)?;
        self.read_others(disk, session)?;
        for holder in 0..self.sessions.len() {
            let claims = &mut self.sessions[holder].claims;
            if !keys.iter().any(|&key| claims.contains(&(table, key))) {
                continue;
            }
            if is_gone(disk, holder)? {
                claims.clear();
                continue;
            }
            let holder = (holder, self.sessions[holder].transaction);
            if self.leads_back(disk, session, holder)? {
                // This one gives up, so it mustn't look as if it waited, or
                // the others in the circle would give up too.
                self.write_header(disk, session, None)?;
                self.waiting = false;
                return Ok(Attempt::Deadlock);
            }
            self.waiting = true;
            self.write_header(disk, session, Some(holder))?;
            return Ok(Attempt::Taken);
        }

        let mut entries = Vec::with_capacity(keys.len() * ENTRY);
        for key in keys {
            entries.extend(u64::from(table).to_le_bytes());
            entries.extend(key.to_le_bytes());
        }
        let end = HEADER + self.mine.len() * ENTRY;
        disk.write(FileId::Claims(session), end as u64, &entries)?;
        self.mine.extend(keys.iter().map(|&key| (table, key)));
        self.waiting = false;
        self.write_header(disk, session, None)?;
        Ok(Attempt::Done)
    }

    /// Finds a number for this session, if it has none yet.
    fn join(&mut self, disk: &mut dyn Disk) -> io::Result<usize> {
        if let Some(session) = self.session {
            return Ok(session);
        }
        let mut session = 0;
        while !disk.try_lock(Lock::Session(session), LockKind::Exclusive)? {
            session += 1;
        }
        if let Err(e) = self.start(disk, session) {
            // What the last one to have this number claimed must not seem to
            // be valid again.
            disk.unlock(Lock::Session(session));
            return Err(e);
        }
        self.session = Some(session);
        if let Some(known) = self.sessions.get_mut(session) {
            *known = Session::default();
        }
        Ok(session)
    }

    /// Writes the first header of a session with this number. The last one to
    /// have it may have been killed, so others have to notice that this is a
    /// different transaction.
    fn start(&mut self, disk: &mut dyn Disk, session: usize) -> io::Result<()> {
        self.transaction = match read_header(disk, session)? {
            Some(header) => header[1].wrapping_add(1),
            None => 1,
        };
        self.write_header(disk, session, None)
    }

    fn write_header(
        &self,
        disk: &mut dyn Disk,
        session: usize,
        waits_for: Option<Transaction>,
    ) -> io::Result<()> {
        let (holder, transaction) = waits_for.map_or((0, 0), |(s, t)| (s as u64 + 1, t));
        let count = self.mine.len() as u64;
        let mut bytes = MAGIC.to_vec();
        for field in [self.transaction, count, holder, transaction] {
            bytes.extend(field.to_le_bytes());
        }
        disk.write(FileId::Claims(session), 0, &bytes)
    }

    /// Catches up with what others have claimed.
    fn read_others(&mut self, disk: &mut dyn Disk, own: usize) -> io::Result<()> {
        // Sessions get the lowest free numbers, so there are no gaps.
        for session in 0.. {
            if session != own && !disk.exists(FileId::Claims(session)) {
                break;
            }
            if self.sessions.len() == session {
                self.sessions.push(Session::default());
            }
            if session == own {
                continue;
            }
            // Only a session that was killed leaves half a header.
            let Some([_, transaction, count, holder, waits_for]) = read_header(disk, session)?
            else {
                continue;
            };
            let known = &mut self.sessions[session];
            if known.transaction != transaction {
                known.transaction = transaction;
                known.count = 0;
                known.claims.clear();
            }
            known.waits_for = holder.checked_sub(1).map(|s| (s as usize, waits_for));
            if known.count < count {
                let start = HEADER as u64 + known.count * ENTRY as u64;
                let length = disk.length(FileId::Claims(session))?.saturating_sub(start);
                if length / (ENTRY as u64) < count - known.count {
                    // Nor does any other write a wrong count.
                    continue;
                }
                let mut bytes = vec![0; (count - known.count) as usize * ENTRY];
                disk.read(FileId::Claims(session), start, &mut bytes)?;
                known.count = count;
                for entry in bytes.as_chunks::<ENTRY>().0 {
                    let claim = (read_u64(entry, 0) as PageNo, read_u64(entry, 8));
                    known.claims.insert(claim);
                }
            }
        }
        Ok(())
    }

    /// Whether a transaction waits for this session's, if only through others.
    fn leads_back(
        &self,
        disk: &mut dyn Disk,
        own: usize,
        mut transaction: Transaction,
    ) -> io::Result<bool> {
        // No more steps than there are sessions, in case others are in a
        // circle that this one isn't part of.
        for _ in 0..self.sessions.len() {
            let (session, number) = transaction;
            let Some(known) = self.sessions.get(session) else {
                break;
            };
            let Some(next) = known.waits_for.filter(|_| known.transaction == number) else {
                break;
            };
            if next == (own, self.transaction) {
                // A session that was killed doesn't wait any more.
                return Ok(!is_gone(disk, session)?);
            }
            if is_gone(disk, session)? {
                break;
            }
            transaction = next;
        }
        Ok(false)
    }

    /// Gives up all claims, when the transaction has ended. Others must be
    /// able to see what it committed by then.
    pub fn release(&mut self, disk: &mut dyn Disk) {
        if self.mine.is_empty() && !self.waiting {
            return;
        }
        let large = self.mine.len() > KEPT_ENTRIES;
        self.mine = HashSet::new();
        self.waiting = false;
        self.transaction = self.transaction.wrapping_add(1);
        let Some(session) = self.session else {
            return;
        };
        let result = disk.lock(Lock::Claims, LockKind::Exclusive).and_then(|()| {
            let result = self.write_header(disk, session, None);
            if large {
                // If this fails, the file only stays larger than necessary.
                let _ = disk.truncate(FileId::Claims(session), HEADER as u64);
            }
            disk.unlock(Lock::Claims);
            result
        });
        if result.is_err() {
            // To others, this session is then gone, and so are its claims. It
            // gets a new number when it needs one.
            disk.unlock(Lock::Session(session));
            self.session = None;
        }
    }
}

/// Whether a session, which isn't this one, was closed or killed.
fn is_gone(disk: &mut dyn Disk, session: usize) -> io::Result<bool> {
    let gone = disk.try_lock(Lock::Session(session), LockKind::Shared)?;
    if gone {
        disk.unlock(Lock::Session(session));
    }
    Ok(gone)
}

/// Returns `None` if the file doesn't exist or has no complete header.
fn read_header(disk: &mut dyn Disk, session: usize) -> io::Result<Option<[u64; 5]>> {
    let file = FileId::Claims(session);
    if !disk.exists(file) || disk.length(file)? < HEADER as u64 {
        return Ok(None);
    }
    let mut bytes = [0; HEADER];
    disk.read(file, 0, &mut bytes)?;
    Ok(Some(std::array::from_fn(|i| read_u64(&bytes, i * 8))))
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    let mut value = [0; 8];
    value.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sim_disk::SimDisk;

    /// Three sessions, of which each may seem to wait for the next.
    #[test]
    fn waiting_for_a_transaction_that_has_ended_closes_no_circle() {
        let disk = SimDisk::new();
        let mut sessions: Vec<_> = (0..3)
            .map(|_| {
                let mut disk = disk.program(None);
                disk.open_folder().unwrap();
                (Claims::default(), disk)
            })
            .collect();
        let mut claim = |session: usize, key: u64| {
            let (claims, disk) = &mut sessions[session];
            if key == 0 {
                claims.release(disk);
                return Ok(Vec::new());
            }
            claims.claim(disk, 1, &[key], Some(Duration::ZERO))
        };
        for session in 0..3 {
            claim(session, session as u64 + 1).unwrap();
        }
        assert!(matches!(claim(0, 2), Err(Error::Timeout)));
        // Session 1 starts a new transaction, without the row that session 0
        // still says it waits for.
        claim(1, 0).unwrap();
        claim(1, 4).unwrap();
        assert!(matches!(claim(1, 3), Err(Error::Timeout)));
        assert!(matches!(claim(2, 1), Err(Error::Timeout)));
        // Now it has the row again, and session 0 waits for that.
        claim(1, 2).unwrap();
        assert!(matches!(claim(1, 3), Err(Error::Timeout)));
        assert!(matches!(claim(2, 1), Err(Error::Timeout)));
        assert!(matches!(claim(0, 2), Err(Error::Conflict(_))));
    }
}
