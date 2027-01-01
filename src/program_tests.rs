//! Tests with several simulated programs at once, and of the simulation.

use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::interleave::interleave;
use crate::sim_disk::{Fault, SimDisk, Survival};
use crate::storage::disk::{Disk, FileId, Lock, LockKind};
use crate::test_util::Random;
use crate::{Database, Error, QueryResult, Value};

const COUNTERS: u64 = 3;

/// Adds 1 to a counter in the main file, in two steps.
fn count(disk: &mut SimDisk) -> io::Result<()> {
    let mut byte = [0];
    disk.read(FileId::Main, 0, &mut byte)?;
    disk.write(FileId::Main, 0, &[byte[0] + 1])
}

fn disk_with_counter() -> SimDisk {
    SimDisk::with_content(vec![0], Vec::new(), Vec::new())
}

#[test]
fn a_seed_decides_what_happens() {
    let run = |seed| {
        let disk = disk_with_counter();
        let outcome = interleave(&disk, seed, 3, |_, mut disk| {
            for _ in 0..COUNTERS {
                count(&mut disk).unwrap();
            }
        });
        (outcome.trace, disk.content(FileId::Main))
    };
    let mut traces = Vec::new();
    for seed in 0..50 {
        let first = run(seed);
        assert!(first == run(seed), "seed {seed}");
        traces.push(first.0);
    }
    traces.sort();
    traces.dedup();
    assert!(traces.len() > 40, "{}", traces.len());
}

#[test]
fn an_exclusive_lock_prevents_lost_updates() {
    let mut lost = 0;
    for seed in 0..200 {
        for locked in [true, false] {
            let disk = disk_with_counter();
            let outcome = interleave(&disk, seed, 3, |_, mut disk| {
                for _ in 0..COUNTERS {
                    if locked {
                        disk.lock("counter", LockKind::Exclusive).unwrap();
                    }
                    count(&mut disk).unwrap();
                    if locked {
                        disk.unlock("counter").unwrap();
                    }
                }
            });
            assert!(!outcome.deadlock);
            let correct = disk.content(FileId::Main) == [3 * COUNTERS as u8];
            assert!(correct || !locked, "seed {seed}");
            lost += u32::from(!correct);
        }
    }
    // The simulation has to find the mistake in the version without a lock.
    assert!(lost > 100, "{lost}");
}

#[test]
fn shared_locks_only_exclude_exclusive_ones() {
    use LockKind::{Exclusive, Shared};
    let disk = SimDisk::new();
    // Handles are separate even if they belong to one program.
    for other in [disk.clone(), disk.program(None)] {
        disk.lock("a", Shared).unwrap();
        assert!(other.try_lock("a", Shared).unwrap());
        assert!(!disk.clone().try_lock("a", Exclusive).unwrap());
        other.unlock("a").unwrap();
        disk.unlock("a").unwrap();
        assert!(other.try_lock("a", Exclusive).unwrap());
        assert!(!disk.try_lock("a", Shared).unwrap());
        assert!(disk.try_lock("b", Shared).unwrap());
        // Dropping a handle releases its locks.
        drop(other);
        assert!(disk.try_lock("a", Exclusive).unwrap());
        disk.unlock("a").unwrap();
        disk.unlock("b").unwrap();
    }
}

/// A program that waits can go on as soon as the lock is released, rather than
/// only once the other has finished.
#[test]
fn a_released_lock_can_be_taken_at_once() {
    let mut handovers = 0;
    for seed in 0..50 {
        let order = Mutex::new(Vec::new());
        interleave(&SimDisk::new(), seed, 2, |index, disk| {
            for _ in 0..4 {
                disk.lock("a", LockKind::Exclusive).unwrap();
                order.lock().unwrap().push(index);
                // Time for the other to start waiting.
                for _ in 0..10 {
                    disk.exists(FileId::Main);
                }
                disk.unlock("a").unwrap();
            }
        });
        let mut order = order.into_inner().unwrap();
        order.dedup();
        handovers += order.len() - 1;
    }
    assert!(handovers > 100, "{handovers}");
}

#[test]
fn a_deadlock_is_noticed() {
    let mut deadlocks = 0;
    for seed in 0..100 {
        let disk = SimDisk::new();
        let outcome = interleave(&disk, seed, 2, |index, disk| {
            let names = [["a", "b"], ["b", "a"]][index];
            disk.lock(names[0], LockKind::Exclusive)?;
            disk.lock(names[1], LockKind::Exclusive)
        });
        let failed = outcome.results.iter().filter(|result| result.is_err());
        for result in failed.clone() {
            assert_eq!(result.as_ref().unwrap_err().kind(), io::ErrorKind::Deadlock);
        }
        assert_eq!(failed.count() > 0, outcome.deadlock);
        deadlocks += u32::from(outcome.deadlock);
    }
    assert!((10..90).contains(&deadlocks), "{deadlocks}");
}

/// A program is killed at each operation in turn. Nobody waits for its lock
/// for ever, and only the program itself stops.
#[test]
fn a_killed_program_releases_its_locks() {
    for seed in 0..20 {
        for operation in 0.. {
            let disk = disk_with_counter();
            disk.set_fault(operation, Fault::Kill);
            let outcome = interleave(&disk, seed, 3, |_, mut disk| {
                let mut counted = 0;
                let mut run = || {
                    for _ in 0..COUNTERS {
                        disk.lock("counter", LockKind::Exclusive)?;
                        count(&mut disk)?;
                        counted += 1;
                        disk.unlock("counter")?;
                    }
                    io::Result::Ok(())
                };
                let finished = run().is_ok();
                assert_eq!(finished, !disk.killed());
                (finished, counted)
            });
            assert!(!outcome.deadlock);
            let killed = outcome.results.iter().filter(|result| !result.0).count();
            let counted: u8 = outcome.results.iter().map(|result| result.1).sum();
            assert_eq!(disk.content(FileId::Main), [counted]);
            if killed == 0 {
                assert_eq!(counted, 3 * COUNTERS as u8);
                break;
            }
            assert_eq!(killed, 1);
        }
    }
}

#[test]
fn a_power_failure_stops_every_program() {
    for seed in 0..50 {
        let disk = disk_with_counter();
        disk.set_fault(seed % 20, Fault::Crash);
        let outcome = interleave(&disk, seed, 3, |_, mut disk| {
            loop {
                let mut run = || {
                    disk.lock("counter", LockKind::Exclusive)?;
                    count(&mut disk)?;
                    disk.unlock("counter")
                };
                if run().is_err() {
                    return disk.killed();
                }
            }
        });
        assert!(disk.crashed() && !outcome.deadlock);
        assert_eq!(outcome.results, [false; 3]);
        // Nothing was synced, so nothing has to be left.
        assert_eq!(disk.restart(Survival::None).content(FileId::Main), [0]);
    }
}

/// What the kernel has of a killed program's writes is seen by others, but can
/// still be lost in a power failure.
#[test]
fn unsynced_writes_outlive_a_killed_program() {
    let disk = disk_with_counter();
    let mut program = disk.program(None);
    program.write(FileId::Main, 0, &[7]).unwrap();
    program.lock("a", LockKind::Exclusive).unwrap();
    assert!(!disk.try_lock("a", LockKind::Shared).unwrap());
    disk.set_fault(disk.operations(), Fault::Kill);
    assert!(program.sync(FileId::Main).is_err());
    assert!(program.killed() && !disk.killed());
    // Its lock is free, even though its handle still exists.
    assert!(disk.try_lock("a", LockKind::Exclusive).unwrap());
    assert!(program.read(FileId::Main, 0, &mut [0]).is_err());

    let mut byte = [0];
    let mut other = disk.program(None);
    other.read(FileId::Main, 0, &mut byte).unwrap();
    assert_eq!(byte, [7]);
    assert_eq!(disk.restart(Survival::None).content(FileId::Main), [0]);
    other.sync(FileId::Main).unwrap();
    assert_eq!(disk.restart(Survival::None).content(FileId::Main), [7]);
}

/// The numbers in the table, in order. Each transaction inserts a number and
/// its negative, so neither may be there alone.
fn numbers(db: &mut Database) -> Result<Vec<i64>, Error> {
    let QueryResult::Rows { rows, .. } = db.execute("SELECT n FROM t")? else {
        unreachable!()
    };
    let all: Vec<i64> = rows
        .iter()
        .map(|row| match row[..] {
            [Value::Integer(n)] => n,
            _ => panic!("{row:?}"),
        })
        .collect();
    let mut positive: Vec<_> = all.iter().copied().filter(|&n| n > 0).collect();
    let mut negative: Vec<_> = all.iter().filter(|&&n| n < 0).map(|n| -n).collect();
    positive.sort_unstable();
    negative.sort_unstable();
    assert_eq!(positive, negative);
    Ok(positive)
}

/// Programs have a database open at the same time, and insert rows, while some
/// of them are killed and then the power fails. They see consistent snapshots,
/// and nothing that was committed is lost.
#[test]
fn programs_that_insert_at_the_same_time_lose_nothing() {
    let (mut kills, mut overlaps) = (0, 0);
    for seed in 0..300 {
        let mut random = Random::new(seed);
        let disk = SimDisk::new();
        for _ in 0..random.below(3) {
            disk.set_fault(random.below(600), Fault::Kill);
        }
        let confirmed = Mutex::new(Vec::new());
        let opened = Mutex::new(0);
        let most = Mutex::new(0);
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let run = |number: i64| {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(10_000);
                if db.execute("SELECT n FROM t").is_err() {
                    match db.execute("CREATE TABLE t (n INTEGER)") {
                        // Another was faster.
                        Ok(_) | Err(Error::Semantic(_)) => {}
                        Err(e) => return Err(e),
                    }
                }
                *opened.lock().unwrap() += 1;
                for number in number..number + 3 {
                    let before = confirmed.lock().unwrap().clone();
                    db.execute("BEGIN")?;
                    let found = numbers(&mut db)?;
                    for number in before {
                        assert!(found.contains(&number), "{number} is missing");
                    }
                    db.execute(&format!("INSERT INTO t VALUES ({number})"))?;
                    db.execute(&format!("INSERT INTO t VALUES (-{number})"))?;
                    let mut expected = found;
                    expected.push(number);
                    expected.sort_unstable();
                    assert_eq!(numbers(&mut db)?, expected, "seed {seed}");
                    db.execute("COMMIT")?;
                    confirmed.lock().unwrap().push(number);
                }
                let count = *opened.lock().unwrap();
                let mut most = most.lock().unwrap();
                *most = count.max(*most);
                drop(most);
                *opened.lock().unwrap() -= 1;
                db.close()
            };
            for round in 0..3 {
                if let Err(e) = run(index as i64 * 100 + round * 10 + 1) {
                    assert!(disk.killed(), "seed {seed}: {e}");
                    return true;
                }
            }
            // It may have happened at the very end, which is no error.
            disk.killed()
        });
        assert!(!outcome.deadlock, "seed {seed}");
        let killed = outcome.results.iter().filter(|&&killed| killed).count();
        kills += killed;
        overlaps += u32::from(most.into_inner().unwrap() > 1);
        if killed == 0 {
            // The last program has tidied up.
            assert!(!disk.has_folder(), "seed {seed}");
            assert!(!disk.exists(FileId::Log) && !disk.exists(FileId::Log2));
        }

        let confirmed = confirmed.into_inner().unwrap();
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            let disk = disk.restart(survival);
            let mut db = Database::open_on(Box::new(disk)).unwrap();
            let Ok(found) = numbers(&mut db) else {
                assert!(confirmed.is_empty());
                continue;
            };
            for number in &confirmed {
                assert!(found.contains(number), "seed {seed}: {number} is missing");
            }
            // A program may be killed after its commit, but before it says so.
            assert!(found.len() <= confirmed.len() + killed, "seed {seed}");
        }
    }
    assert!(kills > 100 && overlaps > 200, "{kills}, {overlaps}");
}

/// The same with real files and locks, and threads.
#[test]
fn sessions_share_real_files() {
    use crate::storage::disk::RealDisk;
    let directory = std::env::temp_dir().join(format!("tradewind-shared-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir(&directory).unwrap();
    let path = directory.join("t.tradewind");
    let open = || {
        let mut db = Database::open_on(Box::new(RealDisk::open(&path)?))?;
        db.pager.set_checkpoint_size(50_000);
        Ok::<_, Error>(db)
    };
    let mut db = open().unwrap();
    db.execute("CREATE TABLE t (n INTEGER)").unwrap();
    db.close().unwrap();
    std::thread::scope(|scope| {
        for thread in 0..4 {
            scope.spawn(move || {
                // Opening and closing races with the others as well.
                for round in 0..10 {
                    let mut db = open().unwrap();
                    for i in 0..5 {
                        let number = thread * 1000 + round * 10 + i + 1;
                        let before = numbers(&mut db).unwrap().len();
                        let sql = format!("INSERT INTO t VALUES ({number}), (-{number})");
                        db.execute(&sql).unwrap();
                        let after = numbers(&mut db).unwrap();
                        assert!(after.len() > before && after.contains(&number));
                    }
                    db.close().unwrap();
                }
            });
        }
    });
    // Neither the logs nor the lock folder are left.
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 1);
    assert_eq!(numbers(&mut open().unwrap()).unwrap().len(), 200);
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Programs take turns to open a database, while some of them are killed, and
/// then the power fails. No transaction that was committed is lost.
#[test]
fn programs_that_take_turns_lose_nothing() {
    let mut kills = 0;
    for seed in 0..200 {
        let mut random = Random::new(seed);
        let disk = SimDisk::new();
        for _ in 0..random.below(3) {
            disk.set_fault(random.below(250), Fault::Kill);
        }
        let confirmed = Mutex::new(Vec::new());
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let run = |number: i64| {
                disk.lock("database", LockKind::Exclusive)?;
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(10_000);
                if db.execute("SELECT n FROM t").is_err() {
                    db.execute("CREATE TABLE t (n INTEGER)")?;
                }
                // Everything confirmed so far has to be there.
                let found = numbers(&mut db)?;
                for number in confirmed.lock().unwrap().iter() {
                    assert!(found.contains(number), "{number} is missing");
                }
                for number in [number, number + 1] {
                    db.execute("BEGIN")?;
                    db.execute(&format!("INSERT INTO t VALUES ({number})"))?;
                    db.execute(&format!("INSERT INTO t VALUES (-{number})"))?;
                    db.execute("COMMIT")?;
                    confirmed.lock().unwrap().push(number);
                }
                db.close()?;
                disk.unlock("database")?;
                Ok::<(), Error>(())
            };
            for round in 0..3 {
                let number = index as i64 * 100 + round * 10 + 1;
                if let Err(e) = run(number) {
                    assert!(disk.killed(), "seed {seed}: {e}");
                    return true;
                }
            }
            false
        });
        assert!(!outcome.deadlock, "seed {seed}");
        let killed = outcome.results.iter().filter(|&&killed| killed).count();
        kills += killed;

        let confirmed = confirmed.into_inner().unwrap();
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            let disk = disk.restart(survival);
            let mut db = Database::open_on(Box::new(disk)).unwrap();
            let found = numbers(&mut db).unwrap();
            for number in &confirmed {
                assert!(found.contains(number), "seed {seed}: {number} is missing");
            }
            // A program may be killed after its commit, but before it says so.
            assert!(found.len() <= confirmed.len() + killed, "seed {seed}");
        }
    }
    assert!(kills > 100, "{kills}");
}

/// The engine makes up random ids and uses hash maps, neither of which may
/// affect the order of what it does on the disk.
#[test]
fn runs_of_the_engine_can_be_repeated() {
    let run = |seed| {
        let disk = SimDisk::new();
        disk.set_fault(40 + seed, Fault::Kill);
        let outcome = interleave(&disk, seed, 3, |index, disk| {
            disk.lock("database", LockKind::Exclusive)?;
            let mut db = Database::open_on(Box::new(disk.clone()))?;
            db.pager.set_checkpoint_size(10_000);
            db.execute(&format!("CREATE TABLE t{index} (n INTEGER)"))?;
            for n in 0..5 {
                db.execute(&format!("INSERT INTO t{index} VALUES ({n})"))?;
            }
            db.close()
        });
        (outcome.trace, disk.operations())
    };
    for seed in 0..30 {
        assert!(run(seed) == run(seed), "seed {seed}");
    }
}

/// A session of a program of its own.
fn session(disk: &SimDisk) -> Database {
    Database::open_on(Box::new(disk.program(None))).unwrap()
}

/// The ids and balances of accounts, in the order of their ids.
fn balances(db: &mut Database) -> Result<Vec<(i64, i64)>, Error> {
    let QueryResult::Rows { rows, .. } = db.execute("SELECT id, balance FROM a")? else {
        unreachable!()
    };
    let accounts = rows.iter().map(|row| match row[..] {
        [Value::Integer(id), Value::Integer(balance)] => (id, balance),
        _ => panic!("{row:?}"),
    });
    let mut accounts: Vec<_> = accounts.collect();
    accounts.sort_unstable();
    Ok(accounts)
}

/// A disk with accounts that have 100 each, closed properly.
fn disk_with_accounts(count: i64) -> SimDisk {
    let disk = SimDisk::new();
    let mut db = session(&disk);
    db.execute("CREATE TABLE a (id INTEGER, balance INTEGER, note INTEGER)")
        .unwrap();
    for id in 0..count {
        db.execute(&format!("INSERT INTO a VALUES ({id}, 100, 0)"))
            .unwrap();
    }
    db.close().unwrap();
    disk
}

fn set(db: &mut Database, id: i64, balance: i64) -> Result<QueryResult, Error> {
    db.execute(&format!("UPDATE a SET balance = {balance} WHERE id = {id}"))
}

/// Programs move amounts between accounts, while some of them are killed and
/// then the power fails. If one overwrote what another did, or saw half of it,
/// the total would change.
#[test]
fn transfers_at_the_same_time_keep_the_total() {
    const ACCOUNTS: i64 = 4;
    let (mut kills, mut conflicts, mut circles) = (0, 0, 0);
    for seed in 0..300 {
        let disk = disk_with_accounts(ACCOUNTS);
        let mut random = Random::new(seed);
        for _ in 0..random.below(3) {
            disk.set_fault(disk.operations() + random.below(1500), Fault::Kill);
        }
        let counts = Mutex::new((0, 0));
        let check = |accounts: &[(i64, i64)]| {
            let total: i64 = accounts.iter().map(|account| account.1).sum();
            assert_eq!((accounts.len(), total), (4, 100 * ACCOUNTS), "seed {seed}");
        };
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let mut random = Random::new(seed * 10 + index as u64);
            let mut transfer = |db: &mut Database| {
                db.execute("BEGIN")?;
                let accounts = balances(db)?;
                check(&accounts);
                let from = random.below(ACCOUNTS as u64) as usize;
                let to = (from + 1 + random.below(ACCOUNTS as u64 - 1) as usize) % 4;
                let amount = random.below(50) as i64 + 1;
                let (id, balance) = accounts[from];
                set(db, id, balance - amount)?;
                let (id, balance) = accounts[to];
                if random.below(3) == 0 {
                    // The same, but the row gets a new place.
                    db.execute(&format!("DELETE FROM a WHERE id = {id}"))?;
                    let balance = balance + amount;
                    db.execute(&format!("INSERT INTO a VALUES ({id}, {balance}, 0)"))?;
                } else {
                    set(db, id, balance + amount)?;
                }
                check(&balances(db)?);
                db.execute("COMMIT")
            };
            let mut run = || {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(20_000);
                for _ in 0..4 {
                    while let Err(e) = transfer(&mut db) {
                        let Error::Conflict(reason) = &e else {
                            return Err(e);
                        };
                        let mut counts = counts.lock().unwrap();
                        counts.0 += 1;
                        counts.1 += u32::from(reason.contains("each other"));
                        drop(counts);
                        db.execute("ROLLBACK")?;
                    }
                }
                db.close()
            };
            if let Err(e) = run() {
                assert!(disk.killed(), "seed {seed}: {e}");
            }
            disk.killed()
        });
        assert!(!outcome.deadlock, "seed {seed}");
        let killed = outcome.results.iter().filter(|&&killed| killed).count();
        kills += killed;
        if killed == 0 {
            assert!(!disk.has_folder(), "seed {seed}");
        }
        let counts = counts.into_inner().unwrap();
        conflicts += counts.0;
        circles += counts.1;
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            check(&balances(&mut session(&disk.restart(survival))).unwrap());
        }
    }
    assert!(
        kills > 100 && conflicts > 1000 && circles > 100,
        "{kills}, {conflicts}, {circles}"
    );
}

#[test]
fn a_change_since_the_snapshot_is_a_conflict() {
    for change in [
        "UPDATE a SET note = 7 WHERE id = 1",
        "DELETE FROM a WHERE id = 1",
    ] {
        let disk = disk_with_accounts(3);
        let (mut one, mut two) = (session(&disk), session(&disk));
        for db in [&mut one, &mut two] {
            db.execute("BEGIN").unwrap();
        }
        // Different rows are no problem, nor are new ones.
        set(&mut one, 0, 1).unwrap();
        set(&mut two, 2, 2).unwrap();
        for db in [&mut one, &mut two] {
            db.execute("INSERT INTO a VALUES (5, 5, 5)").unwrap();
        }
        one.execute(change).unwrap();
        one.execute("COMMIT").unwrap();
        // It still sees the old state.
        assert_eq!(balances(&mut two).unwrap()[0..2], [(0, 100), (1, 100)]);
        let result = set(&mut two, 1, 3);
        assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
        assert!(matches!(set(&mut two, 2, 2), Err(Error::Aborted)));
        two.execute("ROLLBACK").unwrap();

        // A new transaction can do it, and the other now conflicts with that.
        one.execute("BEGIN").unwrap();
        two.execute("BEGIN").unwrap();
        set(&mut two, 0, 4).unwrap();
        two.execute("COMMIT").unwrap();
        assert!(matches!(set(&mut one, 0, 5), Err(Error::Conflict(_))));
        drop(one);
        assert_eq!(balances(&mut two).unwrap()[0], (0, 4));
    }
}

#[test]
fn waiting_ends_after_the_time_limit() {
    let disk = disk_with_accounts(2);
    let (mut one, mut two) = (session(&disk), session(&disk));
    one.execute("BEGIN").unwrap();
    set(&mut one, 0, 1).unwrap();
    for limit in [10, 0, 3] {
        if limit != 10 {
            two.set_wait_limit(Some(Duration::from_secs(limit)));
        }
        for statement in ["BEGIN", "SELECT id FROM a"] {
            // In a transaction, and as one of its own.
            two.execute(statement).unwrap();
            let start = disk.clone().now();
            assert!(matches!(set(&mut two, 0, 2), Err(Error::Timeout)));
            let waited = disk.clone().now() - start;
            assert_eq!(waited, Duration::from_secs(limit));
            if two.in_transaction() {
                two.execute("ROLLBACK").unwrap();
            }
        }
    }
    // Reading and changing other rows never waits.
    two.set_wait_limit(Some(Duration::ZERO));
    set(&mut two, 1, 7).unwrap();
    assert_eq!(balances(&mut two).unwrap(), [(0, 100), (1, 7)]);
    // Undoing the change makes the row free.
    one.execute("ROLLBACK").unwrap();
    set(&mut two, 0, 2).unwrap();
}

/// Each program changes a row, and then the one that the next has changed.
#[test]
fn one_transaction_gives_up_if_they_wait_in_a_circle() {
    for programs in [2, 3] {
        let mut circles = 0;
        for seed in 0..200 {
            let disk = disk_with_accounts(programs);
            let outcome = interleave(&disk, seed, programs as usize, |index, disk| {
                let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
                // Only noticing the circle can end the waiting.
                db.set_wait_limit(None);
                db.execute("BEGIN").unwrap();
                let start = disk.clone().now();
                let index = index as i64;
                let result = set(&mut db, index, 1)
                    .and_then(|_| set(&mut db, (index + 1) % programs, 1))
                    .and_then(|_| db.execute("COMMIT"));
                assert!(disk.clone().now() - start < Duration::from_secs(5));
                match result {
                    Ok(_) => (true, false),
                    Err(Error::Conflict(reason)) => (false, reason.contains("each other")),
                    Err(e) => panic!("seed {seed}: {e}"),
                }
            });
            let gave_up = outcome.results.iter().filter(|result| result.1).count();
            assert!(gave_up <= 1, "seed {seed}");
            assert!(outcome.results.iter().any(|result| result.0), "seed {seed}");
            circles += gave_up;
        }
        assert!(circles > 5, "{programs}: {circles}");
    }
}

/// Each program changes a column of its own in the same row, without noticing
/// the others.
#[test]
fn single_statements_that_conflict_are_run_again() {
    for seed in 0..200 {
        let disk = disk_with_accounts(1);
        interleave(&disk, seed, 3, |index, disk| {
            let mut db = Database::open_on(Box::new(disk)).unwrap();
            let column = ["id", "balance", "note"][index];
            for value in 1..=3 {
                let sql = format!("UPDATE a SET {column} = {value}");
                assert_eq!(db.execute(&sql).unwrap(), QueryResult::Updated(1));
            }
        });
        let QueryResult::Rows { rows, .. } = session(&disk).execute("SELECT * FROM a").unwrap()
        else {
            unreachable!()
        };
        assert_eq!(rows, [vec![Value::Integer(3); 3]], "seed {seed}");
    }
}

#[test]
fn a_table_is_only_created_once() {
    for seed in 0..100 {
        let disk = SimDisk::new();
        let outcome = interleave(&disk, seed, 3, |index, disk| {
            let mut db = Database::open_on(Box::new(disk)).unwrap();
            db.execute(&format!("CREATE TABLE t{index} (n INTEGER)"))
                .unwrap();
            match db.execute("CREATE TABLE t (n INTEGER)") {
                Ok(_) => true,
                Err(Error::Semantic(reason)) => {
                    assert!(reason.contains("already exists"));
                    false
                }
                Err(e) => panic!("seed {seed}: {e}"),
            }
        });
        let created = outcome.results.iter().filter(|&&created| created).count();
        assert_eq!(created, 1, "seed {seed}");
        let mut db = session(&disk);
        for name in ["t", "t0", "t1", "t2"] {
            db.execute(&format!("SELECT * FROM {name}")).unwrap();
        }
    }

    let disk = SimDisk::new();
    let (mut one, mut two) = (session(&disk), session(&disk));
    two.execute("BEGIN").unwrap();
    one.execute("CREATE TABLE t (n INTEGER)").unwrap();
    two.execute("CREATE TABLE other (n INTEGER)").unwrap();
    let result = two.execute("CREATE TABLE t (n INTEGER)");
    assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
}

/// Programs that keep changing single rows don't keep another from changing
/// all of them at once.
#[test]
fn a_large_change_is_not_starved_by_small_ones() {
    const ACCOUNTS: i64 = 30;
    for seed in 0..20 {
        let disk = disk_with_accounts(ACCOUNTS);
        let done = Mutex::new(false);
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let mut db = Database::open_on(Box::new(disk)).unwrap();
            db.set_wait_limit(None);
            if index == 0 {
                let result = db.execute("UPDATE a SET note = 1");
                *done.lock().unwrap() = true;
                assert_eq!(result.unwrap(), QueryResult::Updated(ACCOUNTS as u64));
                return 0;
            }
            for count in 0..2000 {
                if *done.lock().unwrap() {
                    return count;
                }
                set(&mut db, (count * 7 + index as i64) % ACCOUNTS, count).unwrap();
            }
            panic!("seed {seed}: the large change has to wait too long");
        });
        assert!(outcome.results.iter().sum::<i64>() < 300, "seed {seed}");
        let mut db = session(&disk);
        let result = db.execute("SELECT id FROM a WHERE note = 1").unwrap();
        assert!(matches!(result, QueryResult::Rows { rows, .. } if rows.len() == 30));
    }
}

/// A session is killed after it has changed a row. Then another gets its
/// number, and has a disk error at each operation in turn. Nobody has to wait
/// for what either had claimed.
#[test]
fn claims_end_with_their_session_and_despite_errors() {
    let (mut failed, mut operation) = (0, 0);
    loop {
        let disk = disk_with_accounts(2);
        let mut third = session(&disk);
        third.set_wait_limit(Some(Duration::ZERO));
        let first_disk = disk.program(None);
        let mut first = Database::open_on(Box::new(first_disk.clone())).unwrap();
        first.execute("BEGIN").unwrap();
        set(&mut first, 0, 1).unwrap();
        assert!(matches!(set(&mut third, 0, 2), Err(Error::Timeout)));
        disk.set_fault(disk.operations(), Fault::Kill);
        assert!(!first_disk.exists(FileId::Main) || first.execute("COMMIT").is_err());
        assert!(first_disk.killed());

        let mut second = session(&disk);
        let fault = disk.operations() + operation;
        disk.set_fault(fault, Fault::Error);
        second.execute("BEGIN").unwrap_or(QueryResult::Begun);
        let result = set(&mut second, 1, 3);
        if second.in_transaction() {
            let _ = second.execute("ROLLBACK");
        }
        if disk.operations() <= fault {
            result.unwrap();
            break;
        }
        failed += u32::from(result.is_err());
        for db in [&mut third, &mut second] {
            for id in [0, 1] {
                set(db, id, 4).unwrap_or_else(|e| panic!("operation {operation}: {e}"));
            }
        }
        operation += 1;
    }
    assert!(failed > 3, "{failed}");
}

/// A killed session's claim must not hide that somebody else has the row now.
#[test]
fn a_row_can_be_claimed_again_after_its_session_was_killed() {
    let disk = disk_with_accounts(2);
    // Sessions get their numbers in this order.
    let mut live = session(&disk);
    set(&mut live, 1, 1).unwrap();
    let killed_disk = disk.program(None);
    let mut killed = Database::open_on(Box::new(killed_disk.clone())).unwrap();
    killed.execute("BEGIN").unwrap();
    set(&mut killed, 0, 2).unwrap();
    disk.set_fault(disk.operations(), Fault::Kill);
    killed_disk.exists(FileId::Main);
    killed.execute("COMMIT").unwrap_err();

    live.execute("BEGIN").unwrap();
    set(&mut live, 0, 3).unwrap();
    // This one reads the claims of both at once.
    let mut other = session(&disk);
    other.set_wait_limit(Some(Duration::ZERO));
    for _ in 0..2 {
        assert!(matches!(set(&mut other, 0, 4), Err(Error::Timeout)));
    }
    live.execute("COMMIT").unwrap();
    set(&mut other, 0, 4).unwrap();
}

/// A session that couldn't start gives up the number that it was going to
/// have. Otherwise it would seem to have what the last one with that number
/// had claimed.
#[test]
fn a_session_that_cannot_start_claims_nothing() {
    let mut failed = 0;
    for operation in 0..40 {
        let disk = disk_with_accounts(2);
        let killed_disk = disk.program(None);
        let mut killed = Database::open_on(Box::new(killed_disk.clone())).unwrap();
        let mut second = session(&disk);
        let mut third = session(&disk);
        third.set_wait_limit(Some(Duration::ZERO));
        killed.execute("BEGIN").unwrap();
        set(&mut killed, 0, 1).unwrap();
        disk.set_fault(disk.operations(), Fault::Kill);
        assert!(killed.execute("COMMIT").is_err() && killed_disk.killed());

        second.execute("BEGIN").unwrap();
        disk.set_fault(disk.operations() + operation, Fault::Full);
        if set(&mut second, 1, 2).is_ok() {
            continue;
        }
        failed += 1;
        // The second session is still open, and hasn't tried again.
        set(&mut third, 0, 3).unwrap_or_else(|e| panic!("operation {operation}: {e}"));
    }
    assert!(failed > 3, "{failed}");
}

/// An older version only looks at whether the file itself is locked.
#[test]
fn a_new_file_stays_locked_until_it_is_a_database() {
    use crate::storage::disk::RealDisk;
    use crate::storage::pager::Pager;
    let name = format!("tradewind-new-{}.tradewind", std::process::id());
    let path = std::env::temp_dir().join(name);
    let _ = std::fs::remove_file(&path);
    let is_locked = || std::fs::File::open(&path).unwrap().try_lock().is_err();
    let pager = Pager::open(Box::new(RealDisk::open(&path).unwrap())).unwrap();
    assert!(is_locked());
    drop(pager);
    assert!(!is_locked());
    let db = Database::open(&path).unwrap();
    assert!(!is_locked());
    db.close().unwrap();
    std::fs::remove_file(&path).unwrap();
}

/// Otherwise somebody else could change the rows before every new attempt.
#[test]
fn a_statement_that_is_run_again_keeps_its_claims() {
    let disk = disk_with_accounts(1);
    let mut db = session(&disk);
    let mut other = session(&disk);
    other.set_wait_limit(Some(Duration::ZERO));
    let refused = Arc::new(Mutex::new(None));
    let (next, result) = (disk.clone(), refused.clone());
    // Once the statement has its snapshot, and is about to claim the row.
    disk.interrupt(Lock::Claims, move || {
        set(&mut other, 0, 1).unwrap();
        // When it takes its second snapshot.
        next.interrupt(Lock::Snapshots(0), move || {
            let outcome = set(&mut other, 0, 2);
            *result.lock().unwrap() = Some(matches!(outcome, Err(Error::Timeout)));
        });
    });
    // This isn't waiting, so it works without any time for that.
    db.set_wait_limit(Some(Duration::ZERO));
    db.execute("UPDATE a SET note = 1").unwrap();
    assert_eq!(*refused.lock().unwrap(), Some(true));
    assert_eq!(balances(&mut db).unwrap(), [(0, 1)]);
}
