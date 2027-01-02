//! Keeps transactions from changing the same row at the same time.
//!
//! Before a transaction changes a row, it claims it, and keeps the claim until
//! it ends. Each session that has changed anything has a file in the lock
//! folder with its transaction's claims, and holds a lock for as long as it
//! exists. If that lock is free, the session was closed or killed, and its
//! claims don't count.
//!
//! A file starts with a header of four `u64`s: magic bytes, the number of the
//! session's transaction, the number of its claims, and the number of
//! transactions that it waits for. Each claim follows as two `u64`s, for the
//! number of the table or index and the key of the row. Then come the transactions, also as two
//! `u64`s each: the session's number and the transaction's. The files are only
//! used by whoever holds [`Lock::Claims`].
//!
//! A statement that is a transaction of its own, and changes little, doesn't write its
//! claims. It keeps others from committing from its start to its end, so nobody can
//! change its rows meanwhile. It only has to find out that no transaction that is still
//! open has claimed them, which it does when it commits, while it holds [`Lock::Claims`].
//! Whoever claims one of them later does so after the commit, and sees it.

use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::RangeInclusive;
use std::time::Duration;

use super::disk::{Disk, FileId, Lock, LockKind};
use crate::error::{Error, Result};
use crate::interrupt::Interrupter;

pub const MAGIC: &[u8; 8] = b"TRADEWCL";
const HEADER: usize = 32;
const ENTRY: usize = 16;

/// How long to wait before looking again whether a row is free. It doubles
/// each time.
const MIN_PAUSE: Duration = Duration::from_millis(1);
const MAX_PAUSE: Duration = Duration::from_millis(50);

/// How long a transaction that gave up because of a circle leaves the rows to
/// the others. They look again within [`MAX_PAUSE`]. Otherwise it could take
/// the same rows back before they do, and close the circle again.
const YIELD: Duration = Duration::from_millis(100);

/// How many claims a file keeps space for when a transaction ends.
const KEPT_ENTRIES: usize = 4096;

/// The files of sessions with smaller numbers than this stay open, because each claim and
/// each commit of a single statement reads them.
const KEPT_OPEN: usize = 4;

/// The number of a table or index, and the key of a row. For numbers that are
/// assigned automatically, [`NUMBERS`] is added to that of the table, and the
/// other is the largest one that the transaction has taken.
///
/// For keys that a foreign key refers to, it is [`REFERENCES`] that is added to the
/// number of the table that has them. Any number of transactions can claim such a
/// key at once to refer to it, and then [`SHARED`] is added too.
type Claim = (u64, u64);

const NUMBERS: u64 = 1 << 32;
const REFERENCES: u64 = 1 << 33;
const SHARED: u64 = 1 << 34;

/// What to claim of a table or an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Rows of a table, or keys of an index.
    Rows,
    /// Keys of a table, in order to refer to them. Others can do the same.
    Refer,
    /// Keys of a table that it won't have any more. Nobody may refer to them.
    Remove,
}

/// Whether what a transaction has claimed covers this claim.
fn has(claims: &HashSet<Claim>, (table, key): Claim) -> bool {
    claims.contains(&(table, key))
        || table & SHARED != 0 && claims.contains(&(table & !SHARED, key))
}

/// Whether what a transaction has claimed keeps others from making this claim.
fn excludes(claims: &HashSet<Claim>, (table, key): Claim) -> bool {
    claims.contains(&(table & !SHARED, key))
        || table & (REFERENCES | SHARED) == REFERENCES && claims.contains(&(table | SHARED, key))
}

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
    /// The last of the numbers that it has taken for its rows, by table.
    numbers: HashMap<u64, u64>,
    /// The transactions that its own waits for.
    waits_for: Vec<Transaction>,
}

impl Session {
    /// Catches up with what is in the session's file.
    fn read(&mut self, disk: &mut dyn Disk, number: usize) -> io::Result<()> {
        // Only a session that was killed leaves half a header.
        let Some([_, transaction, count, waits]) = read_header(disk, number)? else {
            return Ok(());
        };
        if self.transaction != transaction {
            self.transaction = transaction;
            self.count = 0;
            self.claims.clear();
            self.numbers.clear();
        }
        let new = count.saturating_sub(self.count);
        let claims = read_pairs(disk, number, self.count, new)?;
        for (table, key) in claims {
            match table & NUMBERS {
                0 => _ = self.claims.insert((table, key)),
                // Each is larger than the one before.
                _ => _ = self.numbers.insert(table, key),
            }
        }
        self.count = count;
        let waits = read_pairs(disk, number, count, waits)?;
        self.waits_for = waits.iter().map(|&(s, t)| (s as usize, t)).collect();
        Ok(())
    }
}

#[derive(Default)]
pub struct Claims {
    /// This session's number, once it has claimed anything.
    session: Option<usize>,
    transaction: u64,
    mine: HashSet<Claim>,
    /// The same as [`Session::numbers`]. They are also in `mine`.
    numbers: HashMap<u64, u64>,
    /// The transactions that the file says this one waits for.
    waits_for: Vec<Transaction>,
    /// When to claim rows again at the earliest.
    resume_at: Option<Duration>,
    /// By number. This session's own place isn't used.
    sessions: Vec<Session>,
    /// Whether nobody else can commit until the transaction ends, so that its claims
    /// needn't be written.
    alone: bool,
    /// The claims that weren't written because of that.
    unwritten: HashSet<Claim>,
}

impl Claims {
    /// Claims rows of a table for the current transaction, or something else that
    /// `kind` says. Waits while other transactions have any of them, until the
    /// deadline if there is one.
    /// Returns the rows that weren't claimed yet.
    ///
    /// Rows that are free are claimed at once, even if it has to wait for the
    /// rest. Otherwise a steady stream of small changes could keep a large one
    /// waiting for ever. If this fails because of a circle, all claims of the
    /// transaction are given up.
    pub fn claim(
        &mut self,
        disk: &mut dyn Disk,
        table: u32,
        kind: Kind,
        keys: &[u64],
        deadline: Option<Duration>,
        interrupter: &Interrupter,
    ) -> Result<Vec<u64>> {
        let table = u64::from(table)
            | match kind {
                Kind::Rows => 0,
                Kind::Refer => REFERENCES | SHARED,
                Kind::Remove => REFERENCES,
            };
        let unclaimed =
            |key: &&u64| !has(&self.mine, (table, **key)) && !has(&self.unwritten, (table, **key));
        let new: Vec<u64> = keys.iter().filter(unclaimed).copied().collect();
        if self.alone {
            self.unwritten.extend(new.iter().map(|&key| (table, key)));
            return Ok(new);
        }
        let mut missing = new.clone();
        if let Some(time) = self.resume_at.take_if(|_| !new.is_empty()) {
            let end = deadline.map_or(time, |deadline| deadline.min(time));
            let left = end.saturating_sub(disk.now());
            if !left.is_zero() {
                disk.sleep(left);
            }
        }
        let mut pause = MIN_PAUSE;
        while !missing.is_empty() {
            disk.lock(Lock::Claims, LockKind::Exclusive)?;
            let result = self.attempt(disk, table, &mut missing);
            disk.unlock(Lock::Claims);
            if result? {
                self.release(disk);
                self.resume_at = Some(disk.now() + YIELD);
                return Err(Error::Conflict(
                    "transactions were waiting for each other".into(),
                ));
            }
            if missing.is_empty() {
                break;
            }
            interrupter.check()?;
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
        Ok(new)
    }

    /// Claims those of the rows that are free, which leaves the others in
    /// `keys`. Returns whether waiting for these would never end.
    fn attempt(
        &mut self,
        disk: &mut dyn Disk,
        table: u64,
        keys: &mut Vec<u64>,
    ) -> io::Result<bool> {
        let session = self.join(disk)?;
        self.read_others(disk, Some(session))?;
        let mut holders = Vec::new();
        for (number, other) in self.sessions.iter_mut().enumerate() {
            let is_taken = |key: &u64| excludes(&other.claims, (table, *key));
            if !keys.iter().any(is_taken) {
                continue;
            }
            if is_gone(disk, number)? {
                other.claims.clear();
            } else {
                holders.push((number, other.transaction));
            }
        }

        let (taken, free): (Vec<_>, Vec<_>) = keys.iter().partition(|&&key| {
            let mut sessions = holders.iter().map(|holder| &self.sessions[holder.0]);
            sessions.any(|other| excludes(&other.claims, (table, key)))
        });
        // The first claims of a transaction that waits for nobody are written together with
        // the header, which is most of the time of a small change.
        let is_first = self.mine.is_empty() && self.waits_for.is_empty() && holders.is_empty();
        if !free.is_empty() {
            let mut entries = Vec::with_capacity(HEADER + free.len() * ENTRY);
            if is_first {
                entries.extend(self.header(free.len()));
            }
            for key in &free {
                push_pair(&mut entries, table, *key);
            }
            let end = match is_first {
                true => 0,
                false => HEADER + self.mine.len() * ENTRY,
            };
            let written = disk.write(FileId::Claims(session), end as u64, &entries);
            if written.is_err() && is_first {
                // The claims may be there, and this session doesn't hold them. To others,
                // it is then gone, and so are they. It gets a new number when it needs one.
                disk.unlock(Lock::Session(session));
                self.session = None;
            }
            written?;
            self.mine.extend(free.iter().map(|&key| (table, key)));
        }
        let circle = self.leads_back(disk, session, &holders)?;
        if circle {
            // This one gives up, so it mustn't look as if it waited, or the
            // others in the circle would give up too.
            holders.clear();
        }
        if !free.is_empty() && !is_first || holders != self.waits_for {
            self.waits_for = holders;
            self.write_header(disk, session)?;
        }
        *keys = taken;
        Ok(circle)
    }

    /// Takes numbers for rows of a table, which are larger than `least` and than
    /// those that other transactions have. Returns them, or `None` if there are none
    /// left that fit an `INTEGER`. They are taken until the transaction ends.
    pub fn take_numbers(
        &mut self,
        disk: &mut dyn Disk,
        table: u32,
        least: u64,
        count: u64,
    ) -> io::Result<Option<RangeInclusive<u64>>> {
        disk.lock(Lock::Claims, LockKind::Exclusive)?;
        let result = self.take_free_numbers(disk, NUMBERS | u64::from(table), least, count);
        disk.unlock(Lock::Claims);
        result
    }

    fn take_free_numbers(
        &mut self,
        disk: &mut dyn Disk,
        table: u64,
        least: u64,
        count: u64,
    ) -> io::Result<Option<RangeInclusive<u64>>> {
        let session = self.join(disk)?;
        self.read_others(disk, Some(session))?;
        // Those of a session that is gone only leave a gap.
        let others = self.sessions.iter().map(|other| &other.numbers);
        let taken = others
            .chain([&self.numbers])
            .filter_map(|numbers| numbers.get(&table));
        let before = taken.copied().fold(least, u64::max);
        let last = before.saturating_add(count).min(i64::MAX as u64);
        if last <= before {
            return Ok(None);
        }
        let mut entry = Vec::with_capacity(ENTRY);
        push_pair(&mut entry, table, last);
        let end = HEADER + self.mine.len() * ENTRY;
        disk.write(FileId::Claims(session), end as u64, &entry)?;
        self.mine.insert((table, last));
        self.numbers.insert(table, last);
        self.write_header(disk, session)?;
        Ok(Some(before + 1..=last))
    }

    /// This session's number. Nobody else has it until the session ends, or
    /// gives up its claims.
    pub fn session(&mut self, disk: &mut dyn Disk) -> io::Result<usize> {
        if let Some(session) = self.session {
            return Ok(session);
        }
        disk.lock(Lock::Claims, LockKind::Exclusive)?;
        let result = self.join(disk);
        disk.unlock(Lock::Claims);
        result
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
        // Others take it for this session's from now on. It is of no use, if the
        // last one to have this number was killed.
        disk.remove_temporary(session);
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
        self.write_header(disk, session)
    }

    /// Writes which transactions this waits for, and then the header. The
    /// claims must be there already.
    fn write_header(&self, disk: &mut dyn Disk, session: usize) -> io::Result<()> {
        let file = FileId::Claims(session);
        if !self.waits_for.is_empty() {
            let mut entries = Vec::new();
            for &(holder, transaction) in &self.waits_for {
                push_pair(&mut entries, holder as u64, transaction);
            }
            let end = HEADER + self.mine.len() * ENTRY;
            disk.write(file, end as u64, &entries)?;
        }
        disk.write(file, 0, &self.header(self.mine.len()))
    }

    /// The start of the file, for this many claims.
    fn header(&self, claims: usize) -> Vec<u8> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(self.transaction.to_le_bytes());
        push_pair(&mut bytes, claims as u64, self.waits_for.len() as u64);
        bytes
    }

    /// Catches up with what others have claimed.
    fn read_others(&mut self, disk: &mut dyn Disk, own: Option<usize>) -> io::Result<()> {
        // Sessions get the lowest free numbers, so there are no gaps.
        for session in 0.. {
            let file = FileId::Claims(session);
            if Some(session) != own && !disk.exists(file) {
                break;
            }
            if self.sessions.len() == session {
                self.sessions.push(Session::default());
            }
            if Some(session) != own {
                let result = self.sessions[session].read(disk, session);
                // A program with many sessions would have too many open files
                // if each of them kept those of all others.
                if session >= KEPT_OPEN {
                    disk.close(file);
                }
                result?;
            }
        }
        Ok(())
    }

    /// Whether the transaction is the only one that can commit until it ends. Then its
    /// claims aren't written, and [`Claims::are_free`] has to be asked before it commits.
    pub fn set_alone(&mut self, alone: bool) {
        self.alone = alone;
        self.unwritten.clear();
    }

    /// Whether no other transaction has any of the claims that weren't written. Needs
    /// [`Lock::Claims`], which has to be kept until others can see the commit.
    pub fn are_free(&mut self, disk: &mut dyn Disk) -> io::Result<bool> {
        if self.unwritten.is_empty() {
            return Ok(true);
        }
        self.read_others(disk, self.session)?;
        for (number, other) in self.sessions.iter_mut().enumerate() {
            let mut claims = self.unwritten.iter();
            if !claims.any(|&claim| excludes(&other.claims, claim)) {
                continue;
            }
            if !is_gone(disk, number)? {
                return Ok(false);
            }
            other.claims.clear();
        }
        Ok(true)
    }

    /// Whether any of these transactions waits for this session's, if only
    /// through others.
    fn leads_back(
        &self,
        disk: &mut dyn Disk,
        own: usize,
        transactions: &[Transaction],
    ) -> io::Result<bool> {
        let mut seen = HashSet::new();
        let mut left = transactions.to_vec();
        while let Some(transaction) = left.pop() {
            let (session, number) = transaction;
            let Some(known) = self.sessions.get(session) else {
                continue;
            };
            let waits = known.transaction == number && !known.waits_for.is_empty();
            // A session that was killed doesn't wait any more.
            if !seen.insert(transaction) || !waits || is_gone(disk, session)? {
                continue;
            }
            if known.waits_for.contains(&(own, self.transaction)) {
                return Ok(true);
            }
            left.extend(&known.waits_for);
        }
        Ok(false)
    }

    /// Whether the transaction has claimed anything.
    pub fn any(&self) -> bool {
        !self.mine.is_empty()
    }

    /// Gives up all claims, when the transaction has ended. Others must be
    /// able to see what it committed by then.
    pub fn release(&mut self, disk: &mut dyn Disk) {
        self.set_alone(false);
        if self.mine.is_empty() && self.waits_for.is_empty() {
            return;
        }
        let large = self.mine.len() > KEPT_ENTRIES;
        self.mine = HashSet::new();
        self.numbers.clear();
        self.waits_for.clear();
        self.transaction = self.transaction.wrapping_add(1);
        let Some(session) = self.session else {
            return;
        };
        let result = disk.lock(Lock::Claims, LockKind::Exclusive).and_then(|()| {
            let result = self.write_header(disk, session);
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
fn read_header(disk: &mut dyn Disk, session: usize) -> io::Result<Option<[u64; 4]>> {
    let file = FileId::Claims(session);
    if !disk.exists(file) {
        return Ok(None);
    }
    let mut bytes = [0; HEADER];
    match disk.read(file, 0, &mut bytes) {
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        result => result?,
    }
    Ok(Some(std::array::from_fn(|i| read_u64(&bytes, i * 8))))
}

/// Reads claims or transactions, which are both pairs of numbers.
fn read_pairs(
    disk: &mut dyn Disk,
    session: usize,
    start: u64,
    count: u64,
) -> io::Result<Vec<(u64, u64)>> {
    let file = FileId::Claims(session);
    let offset = HEADER as u64 + start * ENTRY as u64;
    if count == 0 {
        return Ok(Vec::new());
    }
    let Some(mut bytes) = usize::try_from(count).ok().and_then(|count| {
        let mut bytes = Vec::new();
        let length = count.checked_mul(ENTRY)?;
        bytes.try_reserve_exact(length).ok()?;
        bytes.resize(length, 0);
        Some(bytes)
    }) else {
        return Ok(Vec::new());
    };
    match disk.read(file, offset, &mut bytes) {
        // Only a session that was killed, or gives up its number because of
        // an error, leaves a wrong count.
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(Vec::new()),
        result => result?,
    }
    let entries = bytes.as_chunks::<ENTRY>().0.iter();
    Ok(entries
        .map(|entry| (read_u64(entry, 0), read_u64(entry, 8)))
        .collect())
}

fn push_pair(bytes: &mut Vec<u8>, first: u64, second: u64) {
    bytes.extend(first.to_le_bytes());
    bytes.extend(second.to_le_bytes());
}

fn read_u64(bytes: &[u8], at: usize) -> u64 {
    let mut value = [0; 8];
    value.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::sim_disk::SimDisk;

    fn start(disk: &SimDisk) -> (Claims, SimDisk) {
        let mut disk = disk.program(None);
        disk.open_folder().unwrap();
        (Claims::default(), disk)
    }

    /// Three sessions, of which each may seem to wait for the next.
    #[test]
    fn waiting_for_a_transaction_that_has_ended_closes_no_circle() {
        let disk = SimDisk::new();
        let mut sessions: Vec<_> = (0..3).map(|_| start(&disk)).collect();
        let mut claim = |session: usize, key: u64| {
            let (claims, disk) = &mut sessions[session];
            if key == 0 {
                claims.release(disk);
                return Ok(Vec::new());
            }
            claims.claim(
                disk,
                1,
                Kind::Rows,
                &[key],
                Some(Duration::ZERO),
                &Interrupter::default(),
            )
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

    /// The one that gave up doesn't take the rows back before the other has
    /// had time to look again.
    #[test]
    fn whoever_gives_up_leaves_the_rows_to_the_others() {
        let disk = SimDisk::new();
        let (mut one, mut one_disk) = start(&disk);
        let (mut two, mut two_disk) = start(&disk);
        let now = Some(Duration::ZERO);
        one.claim(
            &mut one_disk,
            1,
            Kind::Rows,
            &[1],
            now,
            &Interrupter::default(),
        )
        .unwrap();
        two.claim(
            &mut two_disk,
            1,
            Kind::Rows,
            &[2],
            now,
            &Interrupter::default(),
        )
        .unwrap();
        let waits = two.claim(
            &mut two_disk,
            1,
            Kind::Rows,
            &[1],
            now,
            &Interrupter::default(),
        );
        assert!(matches!(waits, Err(Error::Timeout)));
        let circle = one.claim(
            &mut one_disk,
            1,
            Kind::Rows,
            &[2],
            None,
            &Interrupter::default(),
        );
        assert!(matches!(circle, Err(Error::Conflict(_))) && !one.any());
        let start = one_disk.now();
        one.claim(
            &mut one_disk,
            1,
            Kind::Rows,
            &[1],
            None,
            &Interrupter::default(),
        )
        .unwrap();
        assert!(one_disk.now() - start > MAX_PAUSE);
        // Only once.
        let start = one_disk.now();
        one.claim(
            &mut one_disk,
            1,
            Kind::Rows,
            &[3],
            None,
            &Interrupter::default(),
        )
        .unwrap();
        assert_eq!(one_disk.now(), start);
    }

    /// Session 2 waits for two others at once, and only the second of them
    /// waits for it.
    #[test]
    fn a_circle_is_found_through_any_of_several_holders() {
        let disk = SimDisk::new();
        let mut sessions: Vec<_> = (0..3).map(|_| start(&disk)).collect();
        let mut claim = |session: usize, keys: &[u64]| {
            let (claims, disk) = &mut sessions[session];
            claims.claim(
                disk,
                1,
                Kind::Rows,
                keys,
                Some(Duration::ZERO),
                &Interrupter::default(),
            )
        };
        for session in 0..3 {
            claim(session, &[session as u64 + 1]).unwrap();
        }
        assert!(matches!(claim(2, &[1, 2, 9]), Err(Error::Timeout)));
        // It has got the row that was free.
        assert!(matches!(claim(0, &[9]), Err(Error::Conflict(_))));
        // That gave up row 1. Session 2 still waits for row 2.
        assert!(matches!(claim(1, &[3]), Err(Error::Conflict(_))));
        claim(2, &[1, 2, 9]).unwrap();
    }

    /// Several can refer to a key, but whoever removes it has to be alone.
    #[test]
    fn claims_can_be_shared() {
        use Kind::{Refer, Remove, Rows};
        let disk = SimDisk::new();
        let mut sessions: Vec<_> = (0..3).map(|_| start(&disk)).collect();
        let mut claim = |session: usize, kind: Kind, expected: &str| {
            let (claims, disk) = &mut sessions[session];
            let end = Some(Duration::ZERO);
            let result = claims.claim(disk, 1, kind, &[7], end, &Interrupter::default());
            let outcome = match result {
                Ok(new) if new.is_empty() => "known",
                Ok(_) => "new",
                Err(Error::Timeout) => "timeout",
                Err(_) => "circle",
            };
            assert_eq!(outcome, expected);
        };
        claim(0, Refer, "new");
        claim(1, Refer, "new");
        claim(0, Refer, "known");
        // This is about a row with the same number.
        claim(2, Rows, "new");
        claim(2, Remove, "timeout");
        // Two that refer to it can't both go on to remove it.
        claim(0, Remove, "timeout");
        claim(1, Remove, "circle");
        claim(0, Remove, "new");
        claim(0, Refer, "known");
        claim(1, Refer, "timeout");
        claim(2, Remove, "timeout");
    }
}
