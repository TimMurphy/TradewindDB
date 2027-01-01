//! Tests with several simulated programs at once, and of the simulation.

use std::io;
use std::sync::Mutex;

use crate::interleave::interleave;
use crate::sim_disk::{Fault, SimDisk, Survival};
use crate::storage::disk::{Disk, FileId, LockKind};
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
                // Transactions can't tell yet that they create the same table.
                if index == 0 && db.execute("SELECT n FROM t").is_err() {
                    db.execute("CREATE TABLE t (n INTEGER)")?;
                }
                *opened.lock().unwrap() += 1;
                for number in number..number + 3 {
                    let before = confirmed.lock().unwrap().clone();
                    db.execute("BEGIN")?;
                    let Ok(found) = numbers(&mut db) else {
                        db.pager.check_usable()?;
                        db.execute("ROLLBACK")?;
                        continue;
                    };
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
        let mut db = Database::open_on(Box::new(RealDisk::open_shared(&path)?))?;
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
