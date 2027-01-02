//! Tests with several programs that use a database at once. Most of them are
//! simulated.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::changes::tests::{check_indexes, try_check_indexes};
use crate::sql::{ast::Command, parse_command};
use crate::storage::disk::{Disk, FileId, Lock, LockKind};
use crate::testing::Random;
use crate::testing::interleave::interleave;
use crate::testing::sim_disk::{Fault, SimDisk, Survival};
use crate::{Database, Error, QueryResult, Value};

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

/// Whoever needs a key that another transaction has added or removed waits for
/// it, and then goes by how that ended.
#[test]
fn transactions_wait_for_the_same_key() {
    let start = || {
        let disk = SimDisk::new();
        let mut db = session(&disk);
        db.execute("CREATE TABLE t (n INTEGER PRIMARY KEY)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1)").unwrap();
        let mut other = session(&disk);
        other.set_wait_limit(Some(Duration::from_secs(1)));
        db.execute("BEGIN").unwrap();
        (db, other)
    };
    let insert = |db: &mut Database, n: i64| db.execute(&format!("INSERT INTO t VALUES ({n})"));

    for (change, n) in [("INSERT INTO t VALUES (2)", 2), ("DELETE FROM t", 1)] {
        let (mut db, mut other) = start();
        db.execute(change).unwrap();
        let result = insert(&mut other, n);
        assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
        // Other keys are free.
        insert(&mut other, 3).unwrap();
        db.execute("COMMIT").unwrap();
        let result = insert(&mut other, n);
        assert_eq!(result.is_ok(), n == 1, "{result:?}");
        check_indexes(&mut other);
    }

    // What a transaction can't see yet is a conflict. Only after that is it
    // against the rules.
    let (mut db, mut other) = start();
    insert(&mut other, 2).unwrap();
    assert!(matches!(insert(&mut db, 2), Err(Error::Conflict(_))));
    db.execute("ROLLBACK").unwrap();
    db.execute("BEGIN").unwrap();
    assert!(matches!(insert(&mut db, 2), Err(Error::Constraint(_))));
    db.execute("ROLLBACK").unwrap();

    // The same if a key that was in use has become free.
    db.execute("BEGIN").unwrap();
    other.execute("DELETE FROM t WHERE n = 2").unwrap();
    assert!(matches!(insert(&mut db, 2), Err(Error::Conflict(_))));
    db.execute("ROLLBACK").unwrap();

    // Changes that leave the key alone don't claim it.
    let (mut db, mut other) = start();
    db.execute("UPDATE t SET n = 1").unwrap();
    let result = insert(&mut other, 1);
    assert!(matches!(result, Err(Error::Constraint(_))), "{result:?}");
}

/// Programs insert, change and delete rows with the same few keys, while some
/// of them are killed and then the power fails.
#[test]
fn keys_stay_unique_when_programs_use_them_at_the_same_time() {
    let (mut kills, mut inserted, mut refused, mut conflicts) = (0, 0, 0, 0);
    for seed in 0..300 {
        let disk = SimDisk::new();
        let mut db = session(&disk);
        db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT UNIQUE, c INTEGER)")
            .unwrap();
        db.close().unwrap();
        let mut random = Random::new(seed);
        for _ in 0..random.below(3) {
            disk.set_fault(disk.operations() + random.below(1200), Fault::Kill);
        }
        let counts = Mutex::new((0, 0, 0));
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let mut random = Random::new(seed * 10 + index as u64);
            let mut run = || {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(20_000);
                for _ in 0..8 {
                    let in_transaction = random.below(2) == 0;
                    let mut statements = Vec::new();
                    for _ in 0..if in_transaction { 3 } else { 1 } {
                        let (a, b) = (random.below(5) + 1, random.below(5));
                        statements.push(match random.below(5) {
                            0..=2 => {
                                format!("INSERT INTO t VALUES ({a}, '{b}', 0), (-{a}, NULL, 0)")
                            }
                            3 => format!("UPDATE t SET b = '{b}' WHERE a = {a}"),
                            4 if !in_transaction && a < 4 => "REINDEX TABLE t".into(),
                            _ => format!("DELETE FROM t WHERE a = {a} OR a = -{a}"),
                        });
                    }
                    if in_transaction {
                        statements.insert(0, "BEGIN".into());
                        statements.push("COMMIT".into());
                    }
                    for sql in &statements {
                        let result = db.execute(sql);
                        let failed = result.is_err();
                        let mut counts = counts.lock().unwrap();
                        match result {
                            Ok(QueryResult::Inserted(_)) => counts.0 += 1,
                            Ok(_) => {}
                            Err(Error::Constraint(_)) => counts.1 += 1,
                            Err(Error::Conflict(_)) => {
                                assert!(in_transaction, "seed {seed}: {sql}");
                                counts.2 += 1;
                            }
                            Err(e) => return Err(e),
                        }
                        drop(counts);
                        if failed && in_transaction {
                            db.execute("ROLLBACK")?;
                            break;
                        }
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
        kills += outcome.results.iter().filter(|&&killed| killed).count();
        let counts = counts.into_inner().unwrap();
        inserted += counts.0;
        refused += counts.1;
        conflicts += counts.2;
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            check_indexes(&mut session(&disk.restart(survival)));
        }
    }
    assert!(
        kills > 100 && inserted > 1000 && refused > 500 && conflicts > 200,
        "{kills}, {inserted}, {refused}, {conflicts}"
    );
}

/// Transactions that are open at the same time get different numbers, and nobody
/// has to wait.
#[test]
fn automatic_numbers_do_not_wait() {
    let disk = SimDisk::new();
    let table = "CREATE TABLE t (id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, a INTEGER)";
    session(&disk).execute(table).unwrap();
    let insert = "INSERT INTO t (a) VALUES (1), (2), (3)";
    take_turns(
        &disk,
        &[
            (0, "BEGIN", "fine"),
            (0, insert, "fine"),
            (1, "BEGIN", "fine"),
            (1, insert, "fine"),
            (0, insert, "fine"),
            (1, insert, "fine"),
            (1, "COMMIT", "fine"),
            (0, insert, "fine"),
            (1, insert, "fine"),
            (0, "UPDATE t SET id = DEFAULT", "fine"),
            (0, "COMMIT", "fine"),
            // The same goes for numbers that a statement gives itself.
            (0, "BEGIN", "fine"),
            (
                0,
                "INSERT INTO t (id, a) OVERRIDING SYSTEM VALUE VALUES (100, 1)",
                "fine",
            ),
            (1, insert, "fine"),
            (1, "SELECT id FROM t WHERE id > 100", "3 rows"),
            (0, insert, "fine"),
            (0, "COMMIT", "fine"),
            (1, "DELETE FROM t WHERE id >= 100", "fine"),
            // Somebody has added an index, and with that, a definition.
            (0, "BEGIN", "fine"),
            (0, "SELECT id FROM t", "18 rows"),
            (1, "CREATE INDEX i ON t (a)", "fine"),
            (1, insert, "fine"),
            (0, insert, "fine"),
            (0, "COMMIT", "fine"),
            // And has altered the table. The numbers are still fine, but the
            // transaction isn't.
            (0, "BEGIN", "fine"),
            (0, "SELECT id FROM t", "24 rows"),
            (1, "ALTER TABLE t ADD b INTEGER", "fine"),
            (0, insert, "fine"),
            (0, "COMMIT", "conflict"),
            (0, "ROLLBACK", "fine"),
            (1, insert, "fine"),
            // Unless it has changed nothing.
            (0, "BEGIN", "fine"),
            (0, "UPDATE t SET a = 5 WHERE id = -1", "fine"),
            (0, "INSERT INTO t (a) SELECT 1 FROM t WHERE id = -1", "fine"),
            (1, "ALTER TABLE t DROP b", "fine"),
            (0, "COMMIT", "fine"),
            // Or dropped it.
            (0, "BEGIN", "fine"),
            (0, "SELECT id FROM t", "27 rows"),
            (1, "DROP TABLE t", "fine"),
            (0, insert, "conflict"),
        ],
    );
}

/// Without a key, nothing else would notice a number that is there twice. The
/// numbers of each program get larger with its commits.
#[test]
fn automatic_numbers_are_unique_when_programs_insert_at_the_same_time() {
    let (mut kills, mut rows) = (0, 0);
    for seed in 0..200 {
        let disk = SimDisk::new();
        let mut db = session(&disk);
        db.execute("CREATE TABLE t (id INTEGER GENERATED BY DEFAULT AS IDENTITY, a INTEGER)")
            .unwrap();
        db.close().unwrap();
        let mut random = Random::new(seed);
        for _ in 0..random.below(3) {
            disk.set_fault(disk.operations() + random.below(1200), Fault::Kill);
        }
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let mut random = Random::new(seed * 10 + index as u64);
            let mut committed = 0;
            let mut run = || {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(20_000);
                for _ in 0..8 {
                    let count = random.below(4) * 3;
                    let mut statements = vec!["INSERT INTO t (a) VALUES (0) RETURNING id"];
                    if count > 0 {
                        statements = vec![
                            "INSERT INTO t (a) VALUES (1), (2), (3) RETURNING id";
                            count as usize / 3
                        ];
                        statements.insert(0, "BEGIN");
                        statements.push(["COMMIT", "ROLLBACK"][random.below(2) as usize]);
                    }
                    let mut last = committed;
                    for sql in &statements {
                        let QueryResult::Rows { rows, .. } = db.execute(sql)? else {
                            continue;
                        };
                        for row in rows {
                            let Value::Integer(number) = row[0] else {
                                panic!("seed {seed}: {row:?}");
                            };
                            assert!(number > last, "seed {seed}: {number} after {last}");
                            last = number;
                        }
                    }
                    if statements.last() != Some(&"ROLLBACK") {
                        committed = last;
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
        kills += outcome.results.iter().filter(|&&killed| killed).count();
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            let mut db = session(&disk.restart(survival));
            check_indexes(&mut db);
            let twice = "SELECT id FROM t GROUP BY id HAVING COUNT(*) > 1";
            assert_eq!(count(&mut db, twice), 0, "seed {seed}");
            rows += count(&mut db, "SELECT id FROM t");
        }
    }
    assert!(kills > 60 && rows > 10_000, "{kills}, {rows}");
}

fn count(db: &mut Database, sql: &str) -> usize {
    match db.execute(sql).unwrap() {
        QueryResult::Rows { rows, .. } => rows.len(),
        other => panic!("{other:?}"),
    }
}

/// Programs count in rows that the first of them adds. Nothing is counted twice, or
/// not at all, unless nobody was told that it was done.
#[test]
fn counters_are_added_or_changed_by_many_programs() {
    let (mut kills, mut total, mut conflicts) = (0, 0, 0);
    for seed in 0..200 {
        let disk = SimDisk::new();
        let mut db = session(&disk);
        db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, n INTEGER CHECK (n > 0))")
            .unwrap();
        db.close().unwrap();
        let mut random = Random::new(seed);
        for _ in 0..random.below(3) {
            disk.set_fault(disk.operations() + random.below(1200), Fault::Kill);
        }
        let counts = Mutex::new((0, 0));
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let mut random = Random::new(seed * 10 + index as u64);
            let mut run = || {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(20_000);
                for _ in 0..8 {
                    let a = random.below(4);
                    let sql = match random.below(5) {
                        0 => format!("INSERT INTO t VALUES ({a}, 1) ON CONFLICT DO NOTHING"),
                        _ => format!(
                            "INSERT INTO t VALUES ({a}, 1), ({}, 1)
                             ON CONFLICT (a) DO UPDATE SET n = t.n + excluded.n",
                            a + 1
                        ),
                    };
                    let in_transaction = random.below(3) == 0;
                    if in_transaction {
                        db.execute("BEGIN")?;
                        db.execute("SELECT * FROM t")?;
                    }
                    let result = db.execute(&sql).and_then(|result| {
                        if in_transaction {
                            db.execute("COMMIT")?;
                        }
                        Ok(result)
                    });
                    match result {
                        Ok(QueryResult::Inserted(count)) => counts.lock().unwrap().0 += count,
                        Ok(other) => panic!("{other:?}"),
                        Err(Error::Conflict(_)) if in_transaction => {
                            counts.lock().unwrap().1 += 1;
                            db.execute("ROLLBACK")?;
                        }
                        Err(e) => return Err(e),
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
        let counts = counts.into_inner().unwrap();
        conflicts += counts.1;
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            let mut db = session(&disk.restart(survival));
            check_indexes(&mut db);
            let QueryResult::Rows { rows, .. } = db.execute("SELECT SUM(n) FROM t").unwrap() else {
                unreachable!()
            };
            let sum = match rows[0][0] {
                Value::Integer(sum) => sum.cast_unsigned(),
                _ => 0,
            };
            let most = counts.0 + 2 * killed as u64;
            assert!(
                (counts.0..=most).contains(&sum),
                "seed {seed}: {sum}, {most}"
            );
            total += sum;
        }
    }
    assert!(
        kills > 60 && total > 10_000 && conflicts > 50,
        "{kills}, {total}, {conflicts}"
    );
}

/// Creates an index, without adding any rows to it yet.
pub fn begin_build(db: &mut Database, sql: &str) {
    let Ok(Command::Statement(statement)) = parse_command(sql) else {
        panic!("{sql}");
    };
    db.build_rows = 2;
    db.pager.set_wait(Some(Duration::from_secs(1)));
    db.begin().unwrap();
    db.run_statement(statement).unwrap();
    db.commit().unwrap();
}

/// A database with the numbers 1 to 5 in a table.
fn disk_with_numbers() -> SimDisk {
    let disk = SimDisk::new();
    let mut db = session(&disk);
    db.execute("CREATE TABLE t (n INTEGER, text TEXT)").unwrap();
    db.execute("INSERT INTO t (n) VALUES (1), (2), (3), (4), (5)")
        .unwrap();
    disk
}

fn unfinished(disk: &SimDisk) -> Vec<String> {
    let mut db = session(disk);
    db.begin().unwrap();
    db.catalog.unfinished_indexes()
}

/// The first large value of a table is added while it gets an index, which has
/// to find it.
#[test]
fn a_build_finds_new_large_values() {
    let disk = SimDisk::new();
    let (mut db, mut other) = (session(&disk), session(&disk));
    let text = Random::new(1).noise(900);
    other.execute("CREATE TABLE u (a TEXT, b TEXT)").unwrap();
    for i in 0..4 {
        other
            .execute_with("INSERT INTO u (a) VALUES (?)", &[i.to_string().into()])
            .unwrap();
    }
    begin_build(&mut db, "CREATE INDEX j ON u (a)");
    assert!(!db.build_step("j").unwrap());
    let values = [text.clone().into(), Random::new(2).noise(800).into()];
    other
        .execute_with("INSERT INTO u VALUES (?, ?)", &values)
        .unwrap();
    while !db.build_step("j").unwrap() {}
    check_indexes(&mut db);
    let sql = format!("SELECT LENGTH(b) FROM u WHERE a = '{text}'");
    let result = db.execute(&sql).unwrap();
    assert!(matches!(result, QueryResult::Rows { rows, .. } if rows == [[Value::Integer(800)]]));
}

/// Others change rows that the index has already, and some that it doesn't have
/// yet, and aren't held up.
#[test]
fn others_can_commit_while_an_index_is_built() {
    let disk = disk_with_numbers();
    let (mut db, mut other) = (session(&disk), session(&disk));
    other.set_wait_limit(Some(Duration::ZERO));
    // It doesn't know the index when it is committed.
    let mut older = session(&disk);
    older.execute("BEGIN").unwrap();
    older.execute("UPDATE t SET n = 20 WHERE n = 2").unwrap();
    older.execute("INSERT INTO t (n) VALUES (7)").unwrap();

    begin_build(&mut db, "CREATE UNIQUE INDEX i ON t (n)");
    assert_eq!(check_indexes(&mut other), 0);
    assert!(!db.build_step("i").unwrap());
    assert_eq!(check_indexes(&mut other), 2);
    older.execute("COMMIT").unwrap();
    for sql in [
        "INSERT INTO t (n) VALUES (6)",
        "UPDATE t SET n = -n WHERE n = 1 OR n = 4",
        "DELETE FROM t WHERE n = 3 OR n = 20",
        "UPDATE t SET n = 1 WHERE n = 5",
    ] {
        other.execute(sql).unwrap();
        check_indexes(&mut other);
    }
    assert_eq!(check_indexes(&mut other), 1);
    while !db.build_step("i").unwrap() {
        check_indexes(&mut other);
    }
    // -1, -4, 1, 7 and 6.
    assert_eq!(check_indexes(&mut other), 5);
    let result = other.execute("INSERT INTO t (n) VALUES (7)");
    assert!(matches!(result, Err(Error::Constraint(_))), "{result:?}");
}

/// Whatever others commit during a build is fine for them. If it doesn't fit
/// the index, the build fails.
#[test]
fn a_build_gives_way_to_other_changes() {
    for (sql, fits) in [
        // The first two rows are in the index by then, and the last one isn't.
        ("UPDATE t SET n = 1 WHERE n = 2", true),
        ("UPDATE t SET n = 1 WHERE n = 5", true),
        ("INSERT INTO t VALUES (1, '')", true),
        ("UPDATE t SET text = 'LONG' WHERE n = 1", false),
        ("INSERT INTO t VALUES (9, 'LONG')", false),
    ] {
        let disk = disk_with_numbers();
        let (mut db, mut other) = (session(&disk), session(&disk));
        other.execute("UPDATE t SET text = ''").unwrap();
        begin_build(&mut db, "CREATE UNIQUE INDEX i ON t (n, text)");
        assert!(!db.build_step("i").unwrap());
        other.execute(&sql.replace("LONG", &long_key())).unwrap();
        // It doesn't get in the way after it has failed either.
        other.execute("UPDATE t SET n = 3 WHERE n = 4").unwrap();
        other.execute("DELETE FROM t WHERE n = 3").unwrap();
        let error = db.build("i").unwrap_err();
        let is_right = match error {
            Error::Constraint(_) => fits || sql.starts_with("UPDATE"),
            Error::Limit(_) => !fits && sql.starts_with("INSERT"),
            _ => false,
        };
        assert!(is_right, "{sql}: {error}");
        assert!(unfinished(&disk).is_empty());
        other.execute("SELECT * FROM t").unwrap();
        assert!(other.catalog.index("i").is_none());
    }
}

/// Runs each of these statements in turn: for the session with this number, and
/// with whether it should work, conflict or time out.
fn take_turns(disk: &SimDisk, steps: &[(usize, &str, &str)]) {
    let mut sessions = [session(disk), session(disk)];
    for session in &mut sessions {
        session.set_wait_limit(Some(Duration::ZERO));
    }
    for &(number, sql, expected) in steps {
        let result = sessions[number].execute(sql);
        let outcome = match &result {
            Ok(QueryResult::Rows { rows, .. }) => format!("{} rows", rows.len()),
            Ok(_) => "fine".to_string(),
            Err(Error::Conflict(_)) => "conflict".to_string(),
            Err(Error::Timeout) => "timeout".to_string(),
            Err(e) => e.to_string(),
        };
        assert_eq!(outcome, expected, "{sql} in {steps:?}");
    }
    check_indexes(&mut session(disk));
}

/// What a view uses can't be dropped while somebody creates it, or by somebody who
/// doesn't know it.
#[test]
fn views_keep_what_they_use() {
    let create = "CREATE VIEW v AS SELECT n FROM t";
    let cannot = |what: &str, view: &str| {
        format!("{what} can't be dropped, because the view '{view}' uses it")
    };
    for (drop, error) in [
        ("DROP TABLE t", cannot("table 't'", "v")),
        ("ALTER TABLE t DROP n", cannot("column 'n'", "v")),
    ] {
        take_turns(
            &disk_with_numbers(),
            &[
                (0, "BEGIN", "fine"),
                (0, create, "fine"),
                (1, drop, "timeout"),
                (1, "INSERT INTO t VALUES (6, NULL)", "fine"),
                (0, "COMMIT", "fine"),
                (1, drop, &error),
                (1, "SELECT * FROM v", "6 rows"),
            ],
        );
        take_turns(
            &disk_with_numbers(),
            &[
                (1, "BEGIN", "fine"),
                (1, "SELECT * FROM t", "5 rows"),
                (0, create, "fine"),
                (1, drop, "conflict"),
                (1, "ROLLBACK", "fine"),
                (1, drop, &error),
            ],
        );
        take_turns(
            &disk_with_numbers(),
            &[
                (1, "BEGIN", "fine"),
                (1, "SELECT * FROM t", "5 rows"),
                (0, drop, "fine"),
                (1, create, "conflict"),
            ],
        );
    }
    let outer = "CREATE VIEW w AS SELECT n FROM v";
    take_turns(
        &disk_with_numbers(),
        &[
            (0, create, "fine"),
            (1, "BEGIN", "fine"),
            (1, "SELECT * FROM v", "5 rows"),
            (0, outer, "fine"),
            (1, "DROP VIEW v", "conflict"),
            (1, "ROLLBACK", "fine"),
            (1, "DROP VIEW v", &cannot("view 'v'", "w")),
            (0, "DROP VIEW w", "fine"),
            (0, "BEGIN", "fine"),
            (0, outer, "fine"),
            (1, "DROP VIEW v", "timeout"),
            (0, "ROLLBACK", "fine"),
            (0, "BEGIN", "fine"),
            (0, "SELECT * FROM v", "5 rows"),
            (1, "DROP VIEW v", "fine"),
            (1, "CREATE VIEW v AS SELECT 1 AS n", "fine"),
            (0, "SELECT * FROM v", "5 rows"),
            (0, outer, "conflict"),
            (0, "ROLLBACK", "fine"),
            (0, outer, "fine"),
            (0, "SELECT * FROM w", "1 rows"),
        ],
    );
    // A table and a view can't get the same name.
    take_turns(
        &disk_with_numbers(),
        &[
            (0, "BEGIN", "fine"),
            (0, create, "fine"),
            (1, "CREATE TABLE v (n INTEGER)", "timeout"),
            (1, "BEGIN", "fine"),
            (1, "SELECT * FROM t", "5 rows"),
            (0, "COMMIT", "fine"),
            (1, "ALTER TABLE t RENAME TO v", "conflict"),
        ],
    );
    // Renaming a table meanwhile is fine, because views know its number.
    take_turns(
        &disk_with_numbers(),
        &[
            (1, "BEGIN", "fine"),
            (1, "SELECT * FROM t", "5 rows"),
            (0, create, "fine"),
            (1, "ALTER TABLE t RENAME TO u", "fine"),
            (1, "CREATE TABLE t (n INTEGER)", "fine"),
            (1, "COMMIT", "fine"),
            (0, "SELECT * FROM v", "5 rows"),
            (1, "BEGIN", "fine"),
            (
                1,
                "CREATE VIEW x AS SELECT * FROM v, (SELECT count(*) AS c FROM t) AS t",
                "fine",
            ),
            (1, "CREATE TABLE a (b TEXT)", "fine"),
            (1, "CREATE VIEW y AS SELECT * FROM a CROSS JOIN x", "fine"),
            (1, "INSERT INTO a VALUES ('a')", "fine"),
            (1, "SELECT * FROM y", "5 rows"),
            (0, "CREATE TABLE z (b TEXT)", "fine"),
            (1, "COMMIT", "fine"),
            (1, "SELECT * FROM y", "5 rows"),
            (0, "SELECT * FROM y", "5 rows"),
        ],
    );
}

/// Whoever has a snapshot goes on seeing a dropped table, but can't change its
/// rows, also if something else has its pages by then.
#[test]
fn a_dropped_table_conflicts_with_changes_of_its_rows() {
    let others = [
        "INSERT INTO t VALUES (6, NULL)",
        "UPDATE t SET n = 7 WHERE n = 1",
        "DELETE FROM t WHERE n = 2",
    ];
    for sql in others {
        for key in ["", "CREATE UNIQUE INDEX i ON t (n)"] {
            let disk = disk_with_numbers();
            if !key.is_empty() {
                session(&disk).execute(key).unwrap();
            }
            // The change comes first.
            take_turns(
                &disk.fork(),
                &[
                    (0, "BEGIN", "fine"),
                    (0, sql, "fine"),
                    (1, "DROP TABLE t", "fine"),
                    (1, "CREATE TABLE t (n INTEGER, text TEXT)", "fine"),
                    (1, "INSERT INTO t VALUES (1, NULL)", "fine"),
                    (0, "SELECT * FROM t WHERE n = 3", "1 rows"),
                    (0, "COMMIT", "conflict"),
                    (0, "ROLLBACK", "fine"),
                    (0, sql, "fine"),
                ],
            );
            // Or the table is dropped first.
            let (result, end) = match sql.starts_with("INSERT") {
                true => ("fine", "COMMIT"),
                false => ("conflict", "ROLLBACK"),
            };
            take_turns(
                &disk,
                &[
                    (0, "BEGIN", "fine"),
                    (0, "SELECT * FROM t", "5 rows"),
                    (1, "DROP TABLE t", "fine"),
                    (1, "CREATE TABLE u (a INTEGER PRIMARY KEY)", "fine"),
                    (1, "INSERT INTO u VALUES (1), (2), (3)", "fine"),
                    (0, "SELECT * FROM t", "5 rows"),
                    (0, sql, result),
                    (0, end, if end == "COMMIT" { "conflict" } else { "fine" }),
                    (
                        0,
                        "ROLLBACK",
                        if end == "COMMIT" {
                            "fine"
                        } else {
                            "no transaction is open"
                        },
                    ),
                    (0, sql, "there is no table 't'"),
                ],
            );
        }
    }
}

#[test]
fn an_altered_table_conflicts_with_changes_of_its_rows() {
    for alter in [
        "ALTER TABLE t ADD c INTEGER DEFAULT 1",
        "ALTER TABLE t DROP COLUMN text",
        "ALTER TABLE t RENAME n TO number",
        "ALTER TABLE t RENAME TO u",
    ] {
        for change in [
            "INSERT INTO t VALUES (6, NULL)",
            "UPDATE t SET n = 7 WHERE n = 1",
        ] {
            let disk = disk_with_numbers();
            let fixed = [
                (0, "BEGIN", "fine"),
                (0, change, "fine"),
                (1, alter, "fine"),
                (0, "SELECT n, text FROM t WHERE n = 3", "1 rows"),
                (0, "COMMIT", "conflict"),
            ];
            take_turns(&disk, &fixed);
            // If the row is changed first, the table is altered with it.
            let disk = disk_with_numbers();
            let steps = [
                (0, "BEGIN", "fine"),
                (0, alter, "fine"),
                (1, change, "fine"),
                (1, "SELECT n, text FROM t WHERE n > 5", "1 rows"),
                (1, "CREATE INDEX i ON t (n)", "fine"),
            ];
            let commit = match alter.contains("DROP") {
                // Somebody could still be building an index with the column.
                true => "conflict",
                false => "fine",
            };
            take_turns(&disk, &[&steps[..], &[(0, "COMMIT", commit)]].concat());
        }
    }
}

#[test]
fn a_column_without_a_value_needs_a_table_without_rows() {
    for column in ["c INTEGER NOT NULL", "c INTEGER UNIQUE"] {
        let alter = format!("ALTER TABLE u ADD {column}");
        let insert = "INSERT INTO u (a) VALUES (1)";
        let disk = disk_with_numbers();
        let steps = [
            (0, "CREATE TABLE u (a INTEGER)", "fine"),
            (0, "BEGIN", "fine"),
            (0, &alter[..], "fine"),
            (0, "INSERT INTO u VALUES (1, 2), (2, 3)", "fine"),
            (0, "SELECT * FROM u WHERE c = 3", "1 rows"),
        ];
        take_turns(
            &disk.fork(),
            &[
                &steps[..],
                &[(1, insert, "fine"), (0, "COMMIT", "conflict")],
            ]
            .concat(),
        );
        take_turns(
            &disk,
            &[
                &steps[..],
                &[
                    (0, "COMMIT", "fine"),
                    (1, "SELECT * FROM u WHERE c = 3", "1 rows"),
                ],
            ]
            .concat(),
        );
    }
    // The key counts before the commit too.
    let disk = disk_with_numbers();
    let mut db = session(&disk);
    db.execute("CREATE TABLE u (a INTEGER)").unwrap();
    db.execute("BEGIN").unwrap();
    db.execute("ALTER TABLE u ADD c INTEGER PRIMARY KEY")
        .unwrap();
    db.execute("INSERT INTO u VALUES (1, 2)").unwrap();
    let result = db.execute("INSERT INTO u VALUES (3, 2)");
    assert!(matches!(result, Err(Error::Constraint(_))), "{result:?}");
}

/// Two sessions that alter the same table, or use the same name.
#[test]
fn alterations_take_turns() {
    let disk = disk_with_numbers();
    take_turns(
        &disk.fork(),
        &[
            (0, "BEGIN", "fine"),
            (0, "ALTER TABLE t ADD a INTEGER", "fine"),
            (1, "ALTER TABLE t ADD b INTEGER", "timeout"),
            (1, "DROP TABLE t", "timeout"),
            (1, "ALTER TABLE t RENAME TO u", "timeout"),
            (1, "BEGIN", "fine"),
            (1, "SELECT * FROM t", "5 rows"),
            (0, "COMMIT", "fine"),
            (1, "ALTER TABLE t ADD b INTEGER", "conflict"),
            (1, "ROLLBACK", "fine"),
            (1, "ALTER TABLE t ADD b INTEGER", "fine"),
            (1, "SELECT n, a, b FROM t", "5 rows"),
        ],
    );
    take_turns(
        &disk.fork(),
        &[
            (0, "BEGIN", "fine"),
            (0, "ALTER TABLE t RENAME TO u", "fine"),
            (1, "CREATE TABLE u (a INTEGER)", "timeout"),
            (1, "CREATE TABLE v (a INTEGER)", "fine"),
            // Others have changed definitions since, and it has the claims.
            (0, "ALTER TABLE u RENAME TO t", "fine"),
            (0, "ALTER TABLE t RENAME TO w", "fine"),
            (0, "ALTER TABLE w ADD c INTEGER", "fine"),
            (0, "CREATE TABLE t (a INTEGER)", "fine"),
            (0, "COMMIT", "fine"),
            (1, "SELECT n, c FROM w", "5 rows"),
            (1, "SELECT a FROM t", "0 rows"),
            (1, "DROP TABLE v", "fine"),
        ],
    );
    take_turns(
        &disk.fork(),
        &[
            (0, "CREATE INDEX i ON t (n)", "fine"),
            (0, "BEGIN", "fine"),
            (0, "ALTER INDEX i RENAME TO j", "fine"),
            (1, "DROP INDEX i", "timeout"),
            (1, "CREATE INDEX j ON t (n)", "timeout"),
            (1, "CREATE INDEX k ON t (n)", "fine"),
            (0, "ALTER INDEX j RENAME TO i", "fine"),
            (0, "ALTER INDEX i RENAME TO h", "fine"),
            (0, "COMMIT", "fine"),
            (1, "DROP INDEX h", "fine"),
            (1, "DROP INDEX k", "fine"),
            (1, "DROP INDEX i", "there is no index 'i'"),
        ],
    );
    // Altering the table leaves what others call its indexes.
    take_turns(
        &disk.fork(),
        &[
            (0, "CREATE INDEX i ON t (n)", "fine"),
            (0, "CREATE INDEX k ON t (text)", "fine"),
            (0, "BEGIN", "fine"),
            (0, "ALTER TABLE t ADD a INTEGER", "fine"),
            (0, "ALTER INDEX k RENAME TO l", "fine"),
            (1, "ALTER INDEX i RENAME TO j", "fine"),
            (1, "CREATE INDEX i ON t (n)", "fine"),
            (0, "COMMIT", "fine"),
            (1, "DROP INDEX i", "fine"),
            (1, "DROP INDEX j", "fine"),
            (1, "DROP INDEX l", "fine"),
        ],
    );
    // An index can't be created for a column that is dropped meanwhile.
    take_turns(
        &disk,
        &[
            (0, "BEGIN", "fine"),
            (0, "ALTER TABLE t DROP COLUMN n", "fine"),
            (0, "ALTER TABLE t ADD n TEXT DEFAULT 'x'", "fine"),
            (1, "INSERT INTO t VALUES (6, NULL)", "fine"),
            (0, "COMMIT", "fine"),
            (1, "SELECT * FROM t WHERE n = 'x'", "6 rows"),
            (1, "CREATE INDEX i ON t (n)", "fine"),
            (1, "SELECT * FROM t WHERE n = 'x'", "6 rows"),
        ],
    );
}

/// While an index is built, its name and columns are taken. Once its session is
/// gone, it doesn't count any more.
#[test]
fn unfinished_indexes_are_not_in_the_way_of_alterations() {
    for sql in [
        "ALTER INDEX j RENAME TO i",
        "ALTER TABLE t DROP COLUMN n",
        "ALTER TABLE t RENAME n TO m",
    ] {
        for finished in [false, true] {
            let disk = disk_with_numbers();
            let (mut db, mut other) = (session(&disk), session(&disk));
            other.set_wait_limit(Some(Duration::ZERO));
            other.execute("CREATE INDEX j ON t (text)").unwrap();
            begin_build(&mut db, "CREATE INDEX i ON t (n)");
            let result = other.execute("ALTER INDEX i RENAME TO h");
            assert!(matches!(result, Err(Error::Semantic(_))), "{result:?}");
            let result = other.execute(sql);
            if sql.contains(" TO m") {
                result.unwrap();
                while !db.build_step("i").unwrap() {}
                db.pager.end();
                assert_eq!(check_indexes(&mut other), 10);
                continue;
            }
            assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
            if finished {
                while !db.build_step("i").unwrap() {}
                db.pager.end();
                let result = other.execute(sql);
                assert!(matches!(result, Err(Error::Semantic(_))), "{result:?}");
            } else {
                drop(db);
                other.execute(sql).unwrap();
                assert!(other.catalog.unfinished_indexes().is_empty());
            }
            check_indexes(&mut other);
        }
    }
}

/// What others commit before a table is dropped goes with it, also if the
/// transaction that drops it doesn't know that yet.
#[test]
fn a_table_is_dropped_as_it_is_at_the_commit() {
    let disk = disk_with_numbers();
    let text = Random::new(1).noise(9000);
    let insert = format!("INSERT INTO t VALUES (6, '{text}')");
    take_turns(
        &disk,
        &[
            (0, "BEGIN", "fine"),
            (0, "DROP TABLE t", "fine"),
            // This gives the table a tree for large values.
            (1, &insert, "fine"),
            (1, "CREATE TABLE u (a INTEGER)", "fine"),
            (1, "CREATE TABLE t (a INTEGER)", "table 't' already exists"),
            (0, "CREATE TABLE t (a INTEGER)", "fine"),
            (0, "INSERT INTO t VALUES (1)", "fine"),
            (0, "COMMIT", "fine"),
            (0, "SELECT a FROM u", "0 rows"),
            (1, "SELECT a FROM t", "1 rows"),
        ],
    );
}

#[test]
fn names_of_dropped_tables_are_claimed() {
    let disk = disk_with_numbers();
    take_turns(
        &disk.fork(),
        &[
            (0, "BEGIN", "fine"),
            (0, "DROP TABLE t", "fine"),
            (1, "DROP TABLE t", "timeout"),
            (1, "BEGIN", "fine"),
            (1, "SELECT * FROM t", "5 rows"),
            (0, "COMMIT", "fine"),
            (1, "DROP TABLE t", "conflict"),
            (1, "ROLLBACK", "fine"),
            (1, "CREATE TABLE t (a INTEGER)", "fine"),
        ],
    );
    // An index that the transaction doesn't know mustn't be lost silently,
    // because somebody may still be building it.
    take_turns(
        &disk.fork(),
        &[
            (0, "BEGIN", "fine"),
            (0, "DROP TABLE t", "fine"),
            (1, "CREATE INDEX i ON t (n)", "fine"),
            (0, "COMMIT", "conflict"),
            (0, "ROLLBACK", "fine"),
            (0, "DROP TABLE t", "fine"),
            (1, "CREATE INDEX i ON t (n)", "there is no table 't'"),
        ],
    );
    // A build isn't disturbed.
    let (mut db, mut other) = (session(&disk), session(&disk));
    other.set_wait_limit(Some(Duration::ZERO));
    begin_build(&mut db, "CREATE INDEX i ON t (n)");
    assert!(matches!(other.execute("DROP TABLE t"), Err(Error::Timeout)));
    while !db.build_step("i").unwrap() {}
    db.pager.end();
    other.execute("DROP TABLE t").unwrap();
    check_indexes(&mut db);
}

/// Fits in a row, but not in an index, where each of these takes two bytes.
fn long_key() -> String {
    "\0".repeat(600)
}

/// A transaction that began before there was an index has to be run again if
/// its rows don't fit. A single statement does that by itself.
#[test]
fn older_transactions_can_conflict_with_an_index() {
    let long = long_key();
    let disk = disk_with_numbers();
    let mut db = session(&disk);
    let changes = [
        "INSERT INTO t (n) VALUES (5)".to_string(),
        "UPDATE t SET n = 1 WHERE n = 2".to_string(),
        format!("INSERT INTO t VALUES (6, '{long}')"),
    ];
    for sql in &changes {
        let mut older = session(&disk);
        older.execute("BEGIN").unwrap();
        older.execute(sql).unwrap();
        db.execute("CREATE UNIQUE INDEX i ON t (n)").unwrap();
        db.execute("CREATE INDEX j ON t (text, n)").unwrap();
        let result = older.execute("COMMIT");
        assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
        older.execute("ROLLBACK").unwrap();
        older.execute("BEGIN").unwrap();
        let result = older.execute(sql);
        let is_right = match sql.contains(&long) {
            true => matches!(result, Err(Error::Limit(_))),
            false => matches!(result, Err(Error::Constraint(_))),
        };
        assert!(is_right, "{result:?}");
        db.execute("DROP INDEX i").unwrap();
        db.execute("DROP INDEX j").unwrap();
    }

    // If the index has gone, neither its pages nor its rules matter.
    db.execute("CREATE UNIQUE INDEX i ON t (n)").unwrap();
    let mut older = session(&disk);
    older.execute("BEGIN").unwrap();
    db.execute("DROP INDEX i").unwrap();
    db.execute("CREATE TABLE other (n INTEGER PRIMARY KEY)")
        .unwrap();
    db.execute("INSERT INTO other VALUES (8)").unwrap();
    older.execute("INSERT INTO t (n) VALUES (8)").unwrap();
    let result = older.execute("SELECT text FROM t WHERE n = 5").unwrap();
    assert!(matches!(result, QueryResult::Rows { rows, .. } if rows.len() == 1));
    older.execute("COMMIT").unwrap();
    db.execute("INSERT INTO t (n) VALUES (8)").unwrap();
    assert_eq!(check_indexes(&mut db), 1);
}

/// While an index is built, its name is taken. If the session is gone, so is
/// the index.
#[test]
fn abandoned_builds_are_cleaned_up() {
    let create = "CREATE INDEX i ON t (n)";
    let disk = disk_with_numbers();
    let mut other = session(&disk);
    other.set_wait_limit(Some(Duration::from_secs(1)));
    for how in ["open", create, "DROP INDEX i", "finish"] {
        let mut db = session(&disk);
        begin_build(&mut db, create);
        assert!(!db.build_step("i").unwrap());
        // Opening the database leaves it alone.
        assert_eq!(unfinished(&disk), ["i"]);
        for sql in ["CREATE UNIQUE INDEX i ON t (text)", "DROP INDEX i"] {
            let result = other.execute(sql);
            assert!(matches!(result, Err(Error::Timeout)), "{result:?}");
        }
        if how == "finish" {
            db.build("i").unwrap();
            let result = other.execute(create);
            assert!(matches!(result, Err(Error::Semantic(_))), "{result:?}");
            assert_eq!(check_indexes(&mut other), 5);
            continue;
        }
        drop(db);
        if how != "open" {
            other.execute(how).unwrap();
        }
        assert!(unfinished(&disk).is_empty(), "{how}");
        if how == create {
            assert_eq!(check_indexes(&mut other), 5);
            other.execute("DROP INDEX i").unwrap();
        }
        assert_eq!(check_indexes(&mut other), 0);
    }
}

/// A session has read that an index is unfinished, and by the time that it wants
/// to clean up, the index is finished.
#[test]
fn a_finished_index_is_not_taken_for_an_abandoned_one() {
    let disk = disk_with_numbers();
    let (mut db, mut other) = (session(&disk), session(&disk));
    begin_build(&mut db, "CREATE INDEX i ON t (n)");
    other.begin().unwrap();
    other.pager.end();
    assert_eq!(other.catalog.unfinished_indexes(), ["i"]);
    db.build("i").unwrap();
    other.remove_abandoned_indexes();
    assert_eq!(check_indexes(&mut db), 5);
}

/// A statement that is run again because of a new index has waited for nobody.
#[test]
fn a_new_index_is_not_a_timeout() {
    let mut refused = 0;
    for seed in 0..300 {
        let disk = disk_with_numbers();
        let outcome = interleave(&disk, seed, 2, |index, disk| {
            let mut db = Database::open_on(Box::new(disk)).unwrap();
            if index == 0 {
                let result = db.execute("CREATE UNIQUE INDEX i ON t (n)");
                assert!(matches!(result, Ok(_) | Err(Error::Constraint(_))));
                return false;
            }
            db.set_wait_limit(Some(Duration::ZERO));
            for _ in 0..seed % 10 {
                db.execute("SELECT * FROM t").unwrap();
            }
            match db.execute("INSERT INTO t (n) VALUES (5)") {
                Ok(_) => false,
                Err(Error::Constraint(_)) => true,
                Err(e) => panic!("seed {seed}: {e}"),
            }
        });
        refused += outcome.results.iter().filter(|&&refused| refused).count();
    }
    assert!(refused > 20 && refused < 280, "{refused}");
}

/// Others change rows after the entries of a snapshot have been sorted, and between all
/// commits after that.
#[test]
fn sorted_entries_are_corrected() {
    let (again, refused, steps, _) = correct_sorted_entries(false);
    assert!(
        again > 20 && refused > 3 && steps > 2000,
        "{again} {refused} {steps}"
    );
}

/// The same with entries that are sorted in memory. They make the whole index in one
/// commit if nobody else has made one since, and otherwise they are corrected like the
/// others.
#[test]
fn entries_in_memory_are_corrected() {
    let (again, refused, steps, at_once) = correct_sorted_entries(true);
    assert!(
        again > 2 && refused > 2 && steps > 400 && at_once > 30 && at_once < 200,
        "{again} {refused} {steps} {at_once}"
    );
}

/// Returns how many builds started again, how many were refused, how many steps they
/// took, and how many only took one commit.
fn correct_sorted_entries(in_memory: bool) -> (u32, u32, u32, u32) {
    let (mut again, mut refused, mut steps, mut at_once) = (0, 0, 0, 0);
    for seed in 0..300 {
        let mut random = Random::new(seed);
        let disk = SimDisk::new();
        let (mut db, mut other) = (session(&disk), session(&disk));
        other
            .execute("CREATE TABLE t (n INTEGER, text TEXT)")
            .unwrap();
        let rows: Vec<_> = (0..30).map(|n| format!("({}, 'a')", n * 7 % 30)).collect();
        other
            .execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
            .unwrap();
        let unique = ["", "UNIQUE "][random.below(2) as usize];
        begin_build(&mut db, &format!("CREATE {unique}INDEX i ON t (n)"));
        db.build_rows = 1 + random.below(20) as usize;
        db.unsorted_rows = 0;
        db.pager
            .set_memory([200, 1 << 20][random.below(2) as usize]);
        if in_memory {
            db.build_rows = usize::MAX;
            db.pager.set_memory(1 << 20);
        }
        let (mut progress, mut was_double, mut new) = (None, false, 1000);
        let mut own_steps = 0;
        let result = loop {
            match db.build_part("i", &mut progress) {
                Ok(true) => break Ok(()),
                Ok(false) => {}
                Err(e) => break Err(e),
            }
            steps += 1;
            own_steps += 1;
            for _ in 0..random.below(4) {
                let (a, b) = (random.below(32), random.below(32));
                // No other row has had this.
                new += 1;
                let sql = match random.below(6) {
                    0 => format!("INSERT INTO t VALUES ({new}, 'b')"),
                    1 => format!("UPDATE t SET n = {new} WHERE n = {a}"),
                    2 => format!("DELETE FROM t WHERE n = {a}"),
                    // The last rows, so that their ids are used again.
                    3 => "DELETE FROM t WHERE n > 90".into(),
                    // Two rows swap what they have, if both are there.
                    _ => format!(
                        "UPDATE t SET n = {a} + {b} - n WHERE n IN ({a}, {b})
                           AND (SELECT COUNT(*) FROM t WHERE n IN ({a}, {b})) = 2"
                    ),
                };
                other.execute(&sql).unwrap();
            }
            if random.below(40) == 0 {
                was_double = true;
                other
                    .execute("INSERT INTO t SELECT * FROM t LIMIT 1")
                    .unwrap();
            }
            assert_eq!(other.check().unwrap(), [], "{seed}");
        };
        again += u32::from(progress.unwrap().has_started_again());
        // Sorting is the first step, and a commit with all entries the second.
        at_once += u32::from(own_steps == 1 && result.is_ok());
        match result {
            Ok(()) => db.pager.end(),
            Err(Error::Constraint(_)) => {
                db.rollback();
                refused += 1;
                // Nothing else is a reason, such as an entry that is out of date.
                assert!(!unique.is_empty() && was_double, "{seed}");
            }
            Err(e) => panic!("{seed}: {e}"),
        }
        assert_eq!(other.check().unwrap(), [], "{seed}");
        check_indexes(&mut other);
        drop(db);
        assert!(unfinished(&disk).is_empty());
    }
    (again, refused, steps, at_once)
}

/// A disk error at each operation in turn. Either there is a whole index
/// afterwards, or nothing is left of it.
#[test]
fn a_build_that_fails_leaves_nothing_behind() {
    fail_at_each_operation(usize::MAX);
    fail_at_each_operation(0);
}

fn fail_at_each_operation(unsorted_rows: usize) {
    let (mut operation, mut failed) = (0, 0);
    loop {
        let disk = disk_with_numbers();
        let mut db = session(&disk);
        db.build_rows = 2;
        db.unsorted_rows = unsorted_rows;
        // The entries need a temporary file then.
        db.pager.set_memory(100);
        let fault = disk.operations() + operation;
        disk.set_fault(fault, Fault::Error);
        let result = db.execute("CREATE INDEX i ON t (n)");
        if disk.operations() <= fault {
            break;
        }
        let usable = db.execute("INSERT INTO t (n) VALUES (6)").is_ok();
        if usable {
            check_indexes(&mut db);
            if result.is_err() {
                assert!(db.catalog.unfinished_indexes().is_empty(), "{operation}");
            }
        }
        drop(db);
        let mut db = session(&disk);
        let count = check_indexes(&mut db);
        assert!(unfinished(&disk).is_empty(), "{operation}");
        if result.is_ok() {
            assert!(count >= 5, "{operation}");
        }
        failed += u32::from(result.is_err());
        operation += 1;
    }
    assert!(failed > 20, "{failed}");
}

/// Programs create and drop indexes while others change the rows, and some of
/// them are killed. Then the power fails.
#[test]
fn indexes_are_built_while_programs_change_rows() {
    let (mut kills, mut built, mut refused, mut conflicts, mut left) = (0, 0, 0, 0, 0);
    for seed in 0..300 {
        let disk = SimDisk::new();
        let mut db = session(&disk);
        db.execute("CREATE TABLE t (a INTEGER, b TEXT)").unwrap();
        let rows: Vec<_> = (0..30).map(|a| format!("({a}, 'b{a}')")).collect();
        db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
            .unwrap();
        db.close().unwrap();
        let mut random = Random::new(seed);
        for _ in 0..random.below(3) {
            disk.set_fault(disk.operations() + random.below(1500), Fault::Kill);
        }
        let counts = Mutex::new((0, 0, 0));
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let mut random = Random::new(seed * 10 + index as u64);
            let mut run = || {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(20_000);
                db.build_rows = 1 + random.below(8) as usize;
                db.unsorted_rows = [0, 20, usize::MAX][random.below(3) as usize];
                db.pager
                    .set_memory([300, 1 << 20][random.below(2) as usize]);
                for _ in 0..6 {
                    if index < 2 {
                        let name = ["i", "j"][random.below(2) as usize];
                        let sql = match random.below(7) {
                            5 => format!("REINDEX INDEX {name}"),
                            6 => "REINDEX TABLE t".into(),
                            0..=1 => format!("CREATE UNIQUE INDEX {name} ON t (a)"),
                            2 => format!("CREATE INDEX {name} ON t (b, a)"),
                            _ => format!("DROP INDEX {name}"),
                        };
                        match db.execute(&sql) {
                            Ok(QueryResult::IndexCreated) => counts.lock().unwrap().0 += 1,
                            // It exists already, or doesn't.
                            Ok(_) | Err(Error::Semantic(_)) => {}
                            Err(Error::Constraint(_)) => counts.lock().unwrap().1 += 1,
                            Err(e) => return Err(e),
                        }
                        try_check_indexes(&mut db)?;
                        continue;
                    }
                    let in_transaction = random.below(2) == 0;
                    let mut statements = Vec::new();
                    for _ in 0..if in_transaction { 3 } else { 1 } {
                        let a = random.below(40);
                        // Mostly unique, so that some builds get through.
                        let new = match random.below(6) {
                            0 => random.below(40),
                            _ => 100 + random.below(1000),
                        };
                        statements.push(match random.below(4) {
                            0 | 1 => format!("INSERT INTO t VALUES ({new}, 'new')"),
                            2 => format!("UPDATE t SET a = {new} WHERE a = {a}"),
                            _ => format!("DELETE FROM t WHERE a = {a} OR a > 900"),
                        });
                    }
                    if in_transaction {
                        statements.insert(0, "BEGIN".into());
                        statements.push("COMMIT".into());
                    }
                    for sql in &statements {
                        match db.execute(sql) {
                            Ok(_) => continue,
                            Err(Error::Constraint(_)) => {}
                            Err(Error::Conflict(_)) => {
                                assert!(in_transaction, "seed {seed}: {sql}");
                                counts.lock().unwrap().2 += 1;
                            }
                            Err(e) => return Err(e),
                        }
                        if in_transaction {
                            db.execute("ROLLBACK")?;
                            break;
                        }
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
        let counts = counts.into_inner().unwrap();
        built += counts.0;
        refused += counts.1;
        conflicts += counts.2;
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            let disk = disk.restart(survival);
            // As the killed programs left it, before anything is cleaned up.
            let mut pager = crate::storage::pager::Pager::open(Box::new(disk.clone())).unwrap();
            pager.begin().unwrap();
            let catalog = crate::catalog::Catalog::load(&mut pager).unwrap();
            let abandoned = catalog.unfinished_indexes().len();
            assert!(abandoned <= killed, "seed {seed}");
            left += abandoned;
            drop(pager);
            let mut db = session(&disk);
            check_indexes(&mut db);
            assert!(unfinished(&disk).is_empty(), "seed {seed}");
        }
    }
    assert!(
        kills > 100 && built > 300 && refused > 50 && conflicts > 40 && left > 20,
        "{kills}, {built}, {refused}, {conflicts}, {left}"
    );
}

/// Reads a table in one snapshot, whatever columns it has. Each transaction inserts
/// numbers that add up to 0, and the values of the other columns are all alike.
fn check_cargo(db: &mut Database, table: &str) -> Result<(), Error> {
    let QueryResult::Rows { columns, rows } = db.execute(&format!("SELECT * FROM {table}"))? else {
        unreachable!()
    };
    let mut ids = std::collections::HashSet::new();
    let mut sum = 0;
    for row in &rows {
        for (column, value) in columns.iter().zip(row) {
            match (column.as_str(), value) {
                ("id", Value::Integer(id)) => assert!(ids.insert(*id), "{id} is there twice"),
                ("n" | "m", Value::Integer(n)) => sum += n,
                ("five", Value::Integer(5)) => {}
                ("text", Value::Text(text)) if *text == "text".repeat(100) => {}
                _ => panic!("{column}: {value:?}"),
            }
        }
    }
    assert_eq!(sum, 0);
    Ok(())
}

/// Programs change definitions while others change rows, and some are killed.
#[test]
fn tables_are_altered_while_programs_change_rows() {
    let (mut kills, mut altered, mut inserted, mut conflicts) = (0, 0, 0, 0);
    for seed in 0..300 {
        let disk = SimDisk::new();
        let mut db = session(&disk);
        let create = |name: &str| {
            format!(
                "CREATE TABLE {name} (id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \
                 n INTEGER)"
            )
        };
        db.execute(&create("t")).unwrap();
        db.execute("INSERT INTO t (n) VALUES (1), (2), (-3)")
            .unwrap();
        db.close().unwrap();
        let mut random = Random::new(seed);
        for _ in 0..random.below(3) {
            disk.set_fault(disk.operations() + random.below(1500), Fault::Kill);
        }
        let counts = Mutex::new((0, 0, 0));
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let mut random = Random::new(seed * 10 + index as u64);
            let mut run = || {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(20_000);
                db.build_rows = 1 + random.below(8) as usize;
                db.unsorted_rows = [0, 20, usize::MAX][random.below(3) as usize];
                db.pager
                    .set_memory([300, 1 << 20][random.below(2) as usize]);
                for _ in 0..8 {
                    let table = ["t", "u"][random.below(2) as usize];
                    let n = random.below(100);
                    let text = "text".repeat(100);
                    let in_transaction = random.below(2) == 0;
                    let mut statements = Vec::new();
                    for _ in 0..1 + 2 * i64::from(in_transaction) {
                        statements.push(match random.below(12) {
                            _ if index >= 2 => match random.below(4) {
                                0 | 1 => format!("INSERT INTO {table} (n) VALUES ({n}), (-{n})"),
                                2 => format!("UPDATE {table} SET n = -n"),
                                _ => format!("DELETE FROM {table}"),
                            },
                            0 | 1 => create(table),
                            2 => format!("DROP TABLE {table}"),
                            3 => "ALTER TABLE t RENAME TO u".into(),
                            4 => "ALTER TABLE u RENAME TO t".into(),
                            5 => format!("ALTER TABLE {table} RENAME n TO m"),
                            6 => format!("ALTER TABLE {table} RENAME m TO n"),
                            7 => format!("ALTER TABLE {table} ADD five INTEGER DEFAULT 5"),
                            8 => format!("ALTER TABLE {table} ADD text TEXT DEFAULT '{text}'"),
                            9 => format!("ALTER TABLE {table} DROP five"),
                            10 if !in_transaction => format!("CREATE INDEX i ON {table} (n)"),
                            10 => "ALTER INDEX i RENAME TO j".into(),
                            _ => "DROP INDEX i".into(),
                        });
                    }
                    if in_transaction {
                        statements.insert(0, "BEGIN".into());
                        statements.push("COMMIT".into());
                    }
                    for sql in &statements {
                        let result = db.execute(sql);
                        let failed = result.is_err();
                        let mut counts = counts.lock().unwrap();
                        match result {
                            Ok(QueryResult::TableAltered | QueryResult::TableDropped) => {
                                counts.0 += 1
                            }
                            Ok(QueryResult::Inserted(_)) => counts.1 += 1,
                            Ok(_) => {}
                            // Something exists already, or doesn't.
                            Err(Error::Semantic(_)) => {}
                            Err(Error::Conflict(_)) => {
                                assert!(in_transaction, "seed {seed}: {sql}");
                                counts.2 += 1;
                            }
                            Err(e) => return Err(e),
                        }
                        drop(counts);
                        if failed {
                            break;
                        }
                    }
                    if db.in_transaction() {
                        db.execute("ROLLBACK")?;
                    }
                    for table in ["t", "u"] {
                        match check_cargo(&mut db, table) {
                            Err(Error::Semantic(_)) => {}
                            result => result?,
                        }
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
        kills += outcome.results.iter().filter(|&&killed| killed).count();
        let counts = counts.into_inner().unwrap();
        altered += counts.0;
        inserted += counts.1;
        conflicts += counts.2;
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            let mut db = session(&disk.restart(survival));
            check_indexes(&mut db);
            assert!(db.catalog.unfinished_indexes().is_empty());
            for table in db.tables().unwrap() {
                check_cargo(&mut db, &table.name).unwrap();
            }
        }
    }
    assert!(
        kills > 100 && altered > 500 && inserted > 500 && conflicts > 100,
        "{kills}, {altered}, {inserted}, {conflicts}"
    );
}

/// The name of the only table, and its columns with the smaller and the larger number.
/// Names of columns can be the wrong way round.
fn sizes(db: &mut Database) -> Result<[String; 3], Error> {
    let table = db.tables()?.remove(0).name;
    // This row always stays.
    let sql = format!("SELECT a < b FROM {table} WHERE a + b = 3");
    let QueryResult::Rows { rows, .. } = db.execute(&sql)? else {
        unreachable!()
    };
    let names = match rows[..] {
        [_] if rows[0] == [Value::Boolean(true)] => ["a", "b"],
        [_] => ["b", "a"],
        _ => panic!("{rows:?}"),
    };
    Ok([table, names[0].into(), names[1].into()])
}

/// Reads a view, if it is there. In each row, the second number has to be twice the
/// first one.
fn check_view(db: &mut Database, view: &str) -> Result<usize, Error> {
    let rows = match db.execute(&format!("SELECT * FROM {view}")) {
        Ok(QueryResult::Rows { rows, .. }) => rows,
        Ok(other) => panic!("{other:?}"),
        Err(Error::Semantic(e)) if e == format!("there is no table '{view}'") => return Ok(0),
        Err(e) => return Err(e),
    };
    for row in &rows {
        match row[..] {
            [Value::Integer(small), Value::Integer(large)] => assert_eq!(small * 2, large),
            _ => panic!("{row:?}"),
        }
    }
    assert!(!rows.is_empty());
    Ok(rows.len())
}

/// Programs rename a table and its columns, and create and drop views of it, while
/// others change rows, and some are killed. Each view goes on meaning the same columns.
#[test]
fn views_stay_right_while_programs_change_definitions() {
    let (mut kills, mut done, mut conflicts, mut read) = (0, 0, 0, 0);
    for seed in 0..300 {
        let disk = SimDisk::new();
        session(&disk)
            .execute_script("CREATE TABLE t (a INTEGER, b INTEGER); INSERT INTO t VALUES (1, 2)")
            .unwrap();
        let mut random = Random::new(seed);
        for _ in 0..random.below(3) {
            disk.set_fault(disk.operations() + random.below(1500), Fault::Kill);
        }
        let counts = Mutex::new((0, 0, 0));
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let mut random = Random::new(seed * 10 + index as u64);
            let mut change = |db: &mut Database| {
                db.execute("BEGIN")?;
                let [table, small, large] = sizes(db)?;
                let n = random.below(50) + 3;
                let other = if table == "t" { "u" } else { "t" };
                let sql = match random.below(10) {
                    0 | 1 if index >= 2 => format!("DELETE FROM {table} WHERE a + b > {n}"),
                    2 if index >= 2 => {
                        format!("UPDATE {table} SET a = a * 3, b = b * 3 WHERE a + b > {n}")
                    }
                    _ if index >= 2 => {
                        format!("INSERT INTO {table} ({small}, {large}) VALUES ({n}, {n} * 2)")
                    }
                    0 => format!("ALTER TABLE {table} RENAME TO {other}"),
                    1 | 2 => format!(
                        "ALTER TABLE {table} RENAME a TO x; ALTER TABLE {table} RENAME b TO a; \
                         ALTER TABLE {table} RENAME x TO b"
                    ),
                    3 => format!("ALTER TABLE {table} ADD small INTEGER DEFAULT 9"),
                    4 => format!("ALTER TABLE {table} DROP small"),
                    5 | 6 => {
                        format!("CREATE VIEW v AS SELECT {small} AS small, {large} FROM {table}")
                    }
                    7 => "CREATE VIEW w AS SELECT * FROM v WHERE small IN (SELECT small FROM v)"
                        .into(),
                    8 => "DROP VIEW v".into(),
                    _ => "DROP VIEW w".into(),
                };
                db.execute_script(&sql)?;
                db.execute("COMMIT")
            };
            let mut run = || {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(20_000);
                for _ in 0..8 {
                    let result = change(&mut db);
                    match result {
                        Ok(_) => counts.lock().unwrap().0 += 1,
                        // Something exists already, or doesn't, or is used.
                        Err(Error::Semantic(_)) => {}
                        Err(Error::Conflict(_)) => counts.lock().unwrap().1 += 1,
                        Err(e) => return Err(e),
                    }
                    if db.in_transaction() {
                        db.execute("ROLLBACK")?;
                    }
                    let found = check_view(&mut db, "v")? + check_view(&mut db, "w")?;
                    counts.lock().unwrap().2 += found;
                }
                db.close()
            };
            if let Err(e) = run() {
                assert!(disk.killed(), "seed {seed}: {e}");
            }
            disk.killed()
        });
        assert!(!outcome.deadlock, "seed {seed}");
        kills += outcome.results.iter().filter(|&&killed| killed).count();
        let counts = counts.into_inner().unwrap();
        (done, conflicts, read) = (done + counts.0, conflicts + counts.1, read + counts.2);
        for survival in [Survival::None, Survival::All, Survival::Writes(seed)] {
            let mut db = session(&disk.restart(survival));
            let counts = ["v", "w"].map(|view| check_view(&mut db, view).unwrap());
            // What is shown as their SQL is also right.
            let views = db.views().unwrap();
            db.execute("DROP VIEW IF EXISTS w").unwrap();
            db.execute("DROP VIEW IF EXISTS v").unwrap();
            for view in views {
                db.execute(&view.sql).unwrap();
            }
            assert_eq!(
                ["v", "w"].map(|view| check_view(&mut db, view).unwrap()),
                counts
            );
        }
    }
    assert!(
        kills > 100 && done > 1000 && conflicts > 100 && read > 1000,
        "{kills}, {done}, {conflicts}, {read}"
    );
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

/// Sessions of other versions may take locks, write files or keep indexes in
/// another way, so they must not share a database with this one.
#[test]
fn a_database_that_another_version_has_open_is_refused() {
    let disk = disk_with_accounts(1);
    let first = session(&disk);
    let mut file = disk.program(None);
    file.open_folder().unwrap();
    let length = file.length(FileId::State).unwrap() as usize;
    let mut state = vec![0; length];
    file.read(FileId::State, 0, &mut state).unwrap();

    assert_eq!(state[..12], *b"TRADEWST\x02\0\0\0");
    let mut newer = state.clone();
    newer[8] += 1;
    for other in [newer, state[..8].to_vec()] {
        file.truncate(FileId::State, 0).unwrap();
        file.write(FileId::State, 0, &other).unwrap();
        let result = Database::open_on(Box::new(disk.program(None)));
        assert!(matches!(result, Err(Error::Locked)));
        // Nothing of the other version's has been touched.
        assert!(disk.has_folder());
        let mut now = vec![0; file.length(FileId::State).unwrap() as usize];
        file.read(FileId::State, 0, &mut now).unwrap();
        assert!(now == other);
    }

    file.truncate(FileId::State, 0).unwrap();
    file.write(FileId::State, 0, &state).unwrap();
    assert_eq!(balances(&mut session(&disk)).unwrap(), [(0, 100)]);
    drop(first);
    assert!(!disk.has_folder());
}

/// A statement that is a transaction of its own keeps others from committing instead
/// of writing which rows it has, so it needs few operations, however many sessions
/// there are. It still waits for a transaction that has its row.
#[test]
fn a_single_statement_writes_no_claims() {
    let disk = disk_with_accounts(3);
    let mut sessions: Vec<_> = (0..6).map(|_| session(&disk)).collect();
    for db in &mut sessions {
        set(db, 0, 1).unwrap();
    }
    let counts: Vec<_> = sessions
        .iter_mut()
        .map(|db| {
            let before = disk.operations();
            set(db, 0, 2).unwrap();
            disk.operations() - before
        })
        .collect();
    // With claims, it was more than twice as many, and more for each other session.
    assert!(counts.iter().all(|&count| count <= 20), "{counts:?}");

    let (holder, others) = sessions.split_first_mut().unwrap();
    holder.execute("BEGIN").unwrap();
    set(holder, 1, 3).unwrap();
    let waiting = &mut others[0];
    waiting.set_wait_limit(Some(Duration::ZERO));
    assert!(matches!(set(waiting, 1, 4), Err(Error::Timeout)));
    set(waiting, 2, 4).unwrap();
    holder.execute("COMMIT").unwrap();
    set(waiting, 1, 5).unwrap();
    assert_eq!(balances(waiting).unwrap(), [(0, 2), (1, 5), (2, 4)]);
}

/// A single statement sees commits that aren't synced yet. If it changes nothing
/// because of one, telling so would be acting on what a power failure can undo.
#[test]
fn a_single_statement_does_not_report_what_is_not_synced() {
    for sql in [
        "UPDATE a SET note = 1 WHERE balance = 100",
        "DELETE FROM a WHERE balance = 100",
    ] {
        let disk = disk_with_accounts(1);
        let (mut writer, mut other) = (session(&disk), session(&disk));
        let (mut reader, mut checked) = (session(&disk), false);
        let done = Arc::new(Mutex::new(false));
        let seen = done.clone();
        disk.interrupt(Lock::Sync, move || {
            if std::mem::replace(&mut checked, true) {
                return;
            }
            // The row no longer has this balance, but only in a commit that can
            // still be lost.
            let result = other.execute(sql);
            // So by now it can't be.
            assert_eq!(
                balances(&mut reader).unwrap(),
                [(0, 1)],
                "{sql}: {result:?}"
            );
            *seen.lock().unwrap() = true;
        });
        set(&mut writer, 0, 1).unwrap();
        assert!(*done.lock().unwrap());
    }
}

/// Reading the definitions doesn't count as part of a single statement, which
/// could otherwise fail for being too large.
#[test]
fn a_single_statement_can_follow_a_change_of_definitions() {
    let disk = disk_with_accounts(1);
    let (mut db, mut other) = (session(&disk), session(&disk));
    set(&mut db, 0, 1).unwrap();
    other.execute("CREATE TABLE b (id INTEGER)").unwrap();
    db.pager.set_alone_limit(0);
    set(&mut db, 0, 2).unwrap();
    db.execute("INSERT INTO b VALUES (1)").unwrap();
    assert_eq!(balances(&mut db).unwrap(), [(0, 2)]);
}

/// A query can take long without reading many pages, so a statement with one
/// doesn't keep others from committing while it runs.
#[test]
fn only_statements_without_queries_keep_others_from_committing() {
    let is_alone = |sql: &str| {
        let Command::Statement(statement) = parse_command(sql).unwrap() else {
            unreachable!()
        };
        statement.changes_rows_without_query()
    };
    assert!(is_alone(
        "INSERT INTO a VALUES (1, 2, 3), (4, 5, 6) RETURNING *"
    ));
    assert!(is_alone(
        "UPDATE a SET note = note + 1 WHERE id IN (1, 2) RETURNING id"
    ));
    assert!(is_alone("DELETE FROM a WHERE id = 1"));
    assert!(!is_alone("SELECT * FROM a"));
    assert!(!is_alone("INSERT INTO a SELECT * FROM a"));
    assert!(!is_alone(
        "INSERT INTO a VALUES ((SELECT max(id) FROM a), 2, 3)"
    ));
    assert!(!is_alone(
        "INSERT INTO a VALUES (1, 2, 3) RETURNING (SELECT count(*) FROM a)"
    ));
    assert!(!is_alone("UPDATE a SET note = (SELECT count(*) FROM a)"));
    assert!(!is_alone(
        "UPDATE a SET note = 1 WHERE EXISTS (SELECT 1 FROM a)"
    ));
    assert!(!is_alone("DELETE FROM a WHERE id IN (SELECT id FROM a)"));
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
    // As for a statement that changes many rows.
    db.pager.set_alone_limit(0);
    db.execute("UPDATE a SET note = 1").unwrap();
    assert_eq!(*refused.lock().unwrap(), Some(true));
    assert_eq!(balances(&mut db).unwrap(), [(0, 1)]);
}

/// Programs insert rows while the power fails, the disk reports errors and
/// programs are killed. What one of them was told is saved, or has seen, has to
/// survive, and what failed for certain must not turn up later.
#[test]
fn commits_that_share_a_sync_are_kept_or_refused_together() {
    let (mut confirmed_by, mut uncertain, mut refused_by) = (0, 0, 0);
    for seed in 0..1000 {
        let disk = SimDisk::new();
        let mut db = session(&disk);
        db.execute("CREATE TABLE t (n INTEGER)").unwrap();
        db.close().unwrap();
        let mut random = Random::new(seed);
        let faults = [Fault::Crash, Fault::Kill, Fault::Error, Fault::Error];
        for _ in 0..=random.below(2) {
            let operation = disk.operations() + random.below(700);
            // One after the other, so that an error can't be reported either.
            for next in 0..=random.below(3) {
                disk.set_fault(operation + next, faults[random.below(4) as usize]);
            }
        }
        // What has to be there in the end, and what must not be.
        let (kept, refused) = (Mutex::new(Vec::new()), Mutex::new(Vec::new()));
        let unclear = Mutex::new(0);
        let outcome = interleave(&disk, seed, 4, |index, disk| {
            let run = |number: i64| {
                let mut db = Database::open_on(Box::new(disk.clone()))?;
                db.pager.set_checkpoint_size(30_000);
                for number in number..number + 5 {
                    let seen = numbers(&mut db)?;
                    kept.lock().unwrap().extend(seen);
                    db.execute("BEGIN")?;
                    db.execute(&format!("INSERT INTO t VALUES ({number}), (-{number})"))?;
                    match db.execute("COMMIT") {
                        Ok(_) => kept.lock().unwrap().push(number),
                        Err(e) => {
                            match e {
                                Error::Uncertain(_) => *unclear.lock().unwrap() += 1,
                                _ => refused.lock().unwrap().push(number),
                            }
                            return Err(e);
                        }
                    }
                }
                db.close()
            };
            for round in 0..2 {
                // Errors are expected. The next round opens the database again.
                let _ = run(index as i64 * 100 + round * 10 + 1);
            }
        });
        assert!(!outcome.deadlock, "seed {seed}");
        let (kept, refused) = (kept.into_inner().unwrap(), refused.into_inner().unwrap());
        confirmed_by += kept.len();
        refused_by += refused.len();
        uncertain += unclear.into_inner().unwrap();
        for survival in [
            Survival::None,
            Survival::All,
            Survival::Writes(seed),
            Survival::Sectors(seed),
        ] {
            let mut db = session(&disk.restart(survival));
            let found = numbers(&mut db).unwrap();
            for number in &kept {
                assert!(found.contains(number), "seed {seed}: {number} is missing");
            }
            for number in &refused {
                assert!(!found.contains(number), "seed {seed}: {number} is there");
            }
        }
    }
    assert!(
        confirmed_by > 1000 && uncertain > 100 && refused_by > 100,
        "{confirmed_by}, {uncertain}, {refused_by}"
    );
}

#[test]
fn commits_at_the_same_time_share_a_sync() {
    let (mut commits, mut syncs) = (0, 0);
    for seed in 0..50 {
        let disk = disk_with_accounts(1);
        let before = disk.log_syncs();
        interleave(&disk, seed, 6, |index, disk| {
            let mut db = Database::open_on(Box::new(disk)).unwrap();
            for _ in 0..10 {
                let sql = format!("INSERT INTO a VALUES ({index}, 0, 0)");
                db.execute(&sql).unwrap();
            }
        });
        commits += 60;
        syncs += disk.log_syncs() - before;
    }
    assert!(syncs < commits * 2 / 3, "{syncs} syncs, {commits} commits");
}

/// Another session syncs a commit before the one that wrote it gets to that.
#[test]
fn a_commit_that_somebody_else_has_synced_is_done() {
    let disk = disk_with_accounts(2);
    let (mut first, mut second) = (session(&disk), session(&disk));
    // Starts the log, which takes another sync.
    set(&mut first, 0, 1).unwrap();
    let before = disk.log_syncs();
    disk.interrupt(Lock::Sync, move || {
        set(&mut second, 1, 2).unwrap();
        // It has to have both.
        assert_eq!(balances(&mut second).unwrap(), [(0, 3), (1, 2)]);
    });
    set(&mut first, 0, 3).unwrap();
    assert_eq!(disk.log_syncs(), before + 1);
    assert_eq!(balances(&mut first).unwrap(), [(0, 3), (1, 2)]);
    let mut db = session(&disk.restart(Survival::None));
    assert_eq!(balances(&mut db).unwrap(), [(0, 3), (1, 2)]);
}

/// Otherwise somebody could act on what a power failure then undoes.
#[test]
fn a_commit_is_only_seen_once_it_is_synced() {
    let disk = disk_with_accounts(1);
    let (mut writer, mut reader) = (session(&disk), session(&disk));
    disk.interrupt(Lock::Sync, move || {
        assert_eq!(balances(&mut reader).unwrap(), [(0, 100)]);
    });
    set(&mut writer, 0, 1).unwrap();
    assert_eq!(balances(&mut session(&disk)).unwrap(), [(0, 1)]);
}

/// A program is killed at each operation of a commit. If that leaves the
/// commit in the log, unsynced, the program no longer claims the rows, but
/// nobody may overwrite them without having seen it.
#[test]
fn an_unsynced_commit_of_a_killed_program_is_not_overwritten() {
    let mut conflicts = 0;
    for operation in 0.. {
        let disk = disk_with_accounts(2);
        let (mut killed, mut other) = (session(&disk), session(&disk));
        other.execute("BEGIN").unwrap();
        assert_eq!(balances(&mut other).unwrap(), [(0, 100), (1, 100)]);
        killed.execute("BEGIN").unwrap();
        set(&mut killed, 0, 1).unwrap();
        set(&mut killed, 1, 1).unwrap();
        disk.set_fault(disk.operations() + operation, Fault::Kill);
        if killed.execute("COMMIT").is_ok() {
            break;
        }
        let expected = match set(&mut other, 0, 2) {
            // The other commit isn't there, so nor is its second change.
            Ok(_) => [(0, 2), (1, 100)],
            Err(Error::Conflict(_)) => {
                conflicts += 1;
                other.execute("ROLLBACK").unwrap();
                other.execute("BEGIN").unwrap();
                // Running it again once has to be enough.
                assert_eq!(balances(&mut other).unwrap(), [(0, 1), (1, 1)]);
                set(&mut other, 0, 2).unwrap();
                [(0, 2), (1, 1)]
            }
            Err(e) => panic!("operation {operation}: {e}"),
        };
        other.execute("COMMIT").unwrap();
        for survival in [Survival::None, Survival::All] {
            let mut db = session(&disk.restart(survival));
            assert_eq!(balances(&mut db).unwrap(), expected, "{operation}");
        }
    }
    assert!(conflicts > 3, "{conflicts}");
}

/// The same for a dropped table, which an insert only looks at for the last number.
#[test]
fn an_unsynced_drop_of_a_killed_program_is_noticed_once() {
    let mut conflicts = 0;
    for operation in 0.. {
        let disk = SimDisk::new();
        let (mut killed, mut other) = (session(&disk), session(&disk));
        killed
            .execute("CREATE TABLE t (id INTEGER GENERATED ALWAYS AS IDENTITY, a INTEGER)")
            .unwrap();
        let insert = "INSERT INTO t (a) VALUES (1)";
        other.execute("BEGIN").unwrap();
        other.execute("SELECT * FROM t").unwrap();
        disk.set_fault(disk.operations() + operation, Fault::Kill);
        if killed.execute("DROP TABLE t").is_ok() {
            break;
        }
        match other.execute(insert) {
            Ok(_) => _ = other.execute("COMMIT").unwrap(),
            Err(Error::Conflict(_)) => {
                conflicts += 1;
                other.execute("ROLLBACK").unwrap();
                other.execute("BEGIN").unwrap();
                let result = other.execute(insert);
                assert!(
                    matches!(result, Err(Error::Semantic(_))),
                    "{operation}: {result:?}"
                );
            }
            Err(e) => panic!("operation {operation}: {e}"),
        }
    }
    assert!(conflicts > 3, "{conflicts}");
}

/// A sync fails, and the session can't tell others, because it also gets an
/// error for that, or is killed. The system may not try again to write what it
/// then takes for written, so the next sync alone wouldn't be enough.
#[test]
fn a_failed_sync_that_nobody_heard_of_loses_nothing() {
    let mut saved = 0;
    for operation in 0..30 {
        for then in [Fault::Error, Fault::Kill] {
            let disk = disk_with_accounts(2);
            let (mut first, mut second) = (session(&disk), session(&disk));
            set(&mut first, 0, 1).unwrap();
            disk.set_fault(disk.operations() + operation, Fault::Error);
            disk.set_fault(disk.operations() + operation + 1, then);
            let result = set(&mut first, 0, 2);
            if set(&mut second, 1, 3).is_err() {
                continue;
            }
            saved += 1;
            let found = balances(&mut session(&disk.restart(Survival::None))).unwrap();
            let case = format!("operation {operation}, {then:?}, {result:?}");
            assert_eq!(found[1], (1, 3), "{case}");
            match result {
                Ok(_) => assert_eq!(found[0], (0, 2), "{case}"),
                Err(Error::Uncertain(_)) => {}
                // A kill can turn up before the commit, or after it.
                Err(_) => assert!(then == Fault::Kill || found[0] == (0, 1), "{case}"),
            }
        }
    }
    assert!(saved > 20, "{saved}");
}

#[test]
fn a_failed_sync_stops_every_session() {
    let disk = disk_with_accounts(1);
    let (mut first, mut second) = (session(&disk), session(&disk));
    set(&mut first, 0, 1).unwrap();
    let faulty = disk.clone();
    disk.interrupt(Lock::Sync, move || {
        // It takes this lock and the one for commits, announces the sync,
        // releases the second lock, and syncs.
        faulty.set_fault(faulty.operations() + 4, Fault::Error);
    });
    let syncs = disk.log_syncs();
    assert!(matches!(set(&mut first, 0, 2), Err(Error::Uncertain(_))));
    assert_eq!(disk.log_syncs(), syncs + 1);
    assert!(matches!(
        second.execute("SELECT id FROM a"),
        Err(Error::Io(_))
    ));
    drop((first, second));
    set(&mut session(&disk), 0, 3).unwrap();
}

/// A program is killed during a sync, and the log goes back to what the disk
/// has, as after a failed sync on some systems. Nobody can repair that, so
/// nobody may go on adding commits after the hole.
#[test]
fn a_log_that_lost_commits_stops_every_session() {
    let disk = disk_with_accounts(2);
    let mut killed = session(&disk);
    // In a page of its own, so that the hole isn't noticed while changing it.
    killed.execute("CREATE TABLE b (n INTEGER)").unwrap();
    let (mut second, mut third) = (session(&disk), session(&disk));
    set(&mut killed, 0, 1).unwrap();
    let before = disk.content(FileId::Log);
    let faulty = disk.clone();
    disk.interrupt(Lock::Sync, move || {
        faulty.set_fault(faulty.operations() + 4, Fault::Kill);
    });
    assert!(set(&mut killed, 0, 2).is_err());
    // They know of the commit, but don't show it.
    for db in [&mut second, &mut third] {
        assert_eq!(balances(db).unwrap(), [(0, 1), (1, 100)]);
    }
    let after = disk.content(FileId::Log);
    assert!(before != after && before.len() == after.len());
    for (at, &byte) in before.iter().enumerate() {
        if after[at] != byte {
            disk.damage(FileId::Log, at, byte);
        }
    }
    let result = second.execute("INSERT INTO b VALUES (1)");
    assert!(matches!(result, Err(Error::Uncertain(_))), "{result:?}");
    assert!(matches!(balances(&mut third), Err(Error::Io(_))));
    drop((killed, second, third));
    let found = balances(&mut session(&disk)).unwrap();
    assert_eq!(found, [(0, 1), (1, 100)]);
}

fn disk_with_references() -> SimDisk {
    let disk = SimDisk::new();
    session(&disk)
        .execute_script(
            "CREATE TABLE p (id INTEGER PRIMARY KEY, n INTEGER);
             CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER REFERENCES p);
             INSERT INTO p VALUES (1, 0), (2, 0), (3, 0); INSERT INTO c VALUES (1, 1), (2, NULL)",
        )
        .unwrap();
    disk
}

/// How many rows refer to one that isn't there.
fn broken_references(db: &mut Database) -> Result<usize, Error> {
    let sql = "SELECT c.id FROM c LEFT JOIN p ON c.p = p.id WHERE c.p IS NOT NULL AND p.id IS NULL";
    match db.execute(sql)? {
        QueryResult::Rows { rows, .. } => Ok(rows.len()),
        other => panic!("{other:?}"),
    }
}

/// Two transactions can't break a foreign key together, whichever is first.
#[test]
fn transactions_keep_references_right_together() {
    const NEEDED: &str = "constraint violated: a row of table 'p' can't be changed or deleted, \
                          because the rule 'c_p_fkey' of table 'c' needs it: FOREIGN KEY (p) \
                          REFERENCES p (id)";
    const MISSING: &str = "constraint violated: a row of table 'c' breaks the rule 'c_p_fkey': \
                           FOREIGN KEY (p) REFERENCES p (id)";
    let refer = [
        "INSERT INTO c VALUES (3, 2)",
        "UPDATE c SET p = 2 WHERE id = 2",
        "INSERT INTO c VALUES (2, 2) ON CONFLICT (id) DO UPDATE SET p = excluded.p",
    ];
    let remove = [
        "DELETE FROM p WHERE id = 2",
        "UPDATE p SET id = 5 WHERE id = 2",
    ];
    for (refer, remove) in refer
        .iter()
        .flat_map(|r| remove.iter().map(move |d| (r, d)))
    {
        let run = |steps: &[(usize, &str, &str)]| {
            let disk = disk_with_references();
            take_turns(&disk, steps);
            assert_eq!(
                broken_references(&mut session(&disk)).unwrap(),
                0,
                "{steps:?}"
            );
        };
        // Whoever comes second waits for the other, and then notices what it did.
        run(&[
            (0, "BEGIN", "fine"),
            (0, refer, "fine"),
            (1, remove, "timeout"),
            (0, "COMMIT", "fine"),
            (1, remove, NEEDED),
        ]);
        run(&[
            (0, "BEGIN", "fine"),
            (0, remove, "fine"),
            (1, refer, "timeout"),
            (0, "COMMIT", "fine"),
            (1, refer, MISSING),
        ]);
        run(&[
            (0, "BEGIN", "fine"),
            (0, refer, "fine"),
            (1, remove, "timeout"),
            (0, "ROLLBACK", "fine"),
            (1, remove, "fine"),
        ]);
        // The snapshot is from before.
        run(&[
            (0, "BEGIN", "fine"),
            (0, "SELECT * FROM p", "3 rows"),
            (1, refer, "fine"),
            (0, remove, "conflict"),
        ]);
        run(&[
            (0, "BEGIN", "fine"),
            (0, "SELECT * FROM p", "3 rows"),
            (1, remove, "fine"),
            (0, refer, "conflict"),
        ]);
    }
    // Neither knows what the other does, because nothing has referred to the table.
    for (create, refer) in [
        (
            "CREATE TABLE d (q INTEGER REFERENCES q)",
            "INSERT INTO d VALUES (2)",
        ),
        (
            "ALTER TABLE q ADD q INTEGER REFERENCES q",
            "UPDATE q SET q = 2 WHERE id = 1",
        ),
    ] {
        for remove in [
            "DELETE FROM q WHERE id = 2",
            "UPDATE q SET id = 5 WHERE id = 2",
        ] {
            let disk = SimDisk::new();
            let sql = "CREATE TABLE q (id INTEGER PRIMARY KEY); INSERT INTO q VALUES (1), (2)";
            session(&disk).execute_script(sql).unwrap();
            take_turns(
                &disk.fork(),
                &[
                    (0, "BEGIN", "fine"),
                    (0, create, "fine"),
                    (0, refer, "fine"),
                    (1, remove, "fine"),
                    (0, "COMMIT", "conflict"),
                ],
            );
            take_turns(
                &disk.fork(),
                &[
                    (1, "BEGIN", "fine"),
                    (1, remove, "fine"),
                    (0, create, "fine"),
                    (0, refer, "fine"),
                    (1, "COMMIT", "conflict"),
                ],
            );
            // Other rows don't get in the way.
            take_turns(
                &disk,
                &[
                    (0, "BEGIN", "fine"),
                    (0, create, "fine"),
                    (0, refer, "fine"),
                    (1, "INSERT INTO q VALUES (3)", "fine"),
                    (0, "COMMIT", "fine"),
                ],
            );
        }
    }
    let disk = disk_with_references();
    take_turns(
        &disk,
        &[
            // Several can refer to the same row at once.
            (0, "BEGIN", "fine"),
            (1, "BEGIN", "fine"),
            (0, "INSERT INTO c VALUES (3, 2)", "fine"),
            (1, "INSERT INTO c VALUES (4, 2)", "fine"),
            // What nothing refers to isn't held up, and neither are other columns.
            (1, "UPDATE p SET n = 1 WHERE id = 2", "fine"),
            (1, "DELETE FROM p WHERE id = 3", "fine"),
            (1, "COMMIT", "fine"),
            (0, "COMMIT", "fine"),
            // What the transaction has changed itself isn't a conflict.
            (0, "BEGIN", "fine"),
            (0, "DELETE FROM c WHERE p = 2", "fine"),
            (1, "INSERT INTO c VALUES (5, 1)", "fine"),
            (0, "DELETE FROM p WHERE id = 2", "fine"),
            (0, "COMMIT", "fine"),
        ],
    );
    assert_eq!(broken_references(&mut session(&disk)).unwrap(), 0);
}

/// What a foreign key needs can't go while somebody is adding it.
#[test]
fn what_a_new_foreign_key_needs_is_kept() {
    let create = "CREATE TABLE d (n INTEGER REFERENCES p (n))";
    let disk = || {
        let disk = disk_with_references();
        let sql =
            "UPDATE p SET n = id; CREATE UNIQUE INDEX i ON p (n); CREATE UNIQUE INDEX j ON p (n)";
        session(&disk).execute_script(sql).unwrap();
        disk
    };
    let needed = |name: &str| {
        format!(
            "index '{name}' can't be dropped, because the rule 'd_n_fkey' of table 'd' needs it"
        )
    };
    take_turns(
        &disk(),
        &[
            (0, "BEGIN", "fine"),
            (0, create, "fine"),
            (1, "DROP INDEX i", "timeout"),
            (
                1,
                "DROP TABLE p",
                "table 'p' can't be dropped, because the rule 'c_p_fkey' of table 'c' refers to it",
            ),
            (0, "COMMIT", "fine"),
            (1, "DROP INDEX i", "fine"),
            (1, "DROP INDEX j", &needed("j")),
        ],
    );
    // Each of them leaves the other index.
    take_turns(
        &disk(),
        &[
            (0, create, "fine"),
            (0, "BEGIN", "fine"),
            (1, "BEGIN", "fine"),
            (0, "DROP INDEX i", "fine"),
            (1, "SELECT * FROM p", "3 rows"),
            (0, "COMMIT", "fine"),
            (1, "DROP INDEX j", "conflict"),
            (1, "ROLLBACK", "fine"),
            (1, "DROP INDEX j", &needed("j")),
        ],
    );
    take_turns(
        &disk(),
        &[
            (0, "DROP INDEX i", "fine"),
            (0, "BEGIN", "fine"),
            (0, "SELECT * FROM p", "3 rows"),
            (1, "DROP INDEX j", "fine"),
            (0, create, "conflict"),
        ],
    );
    // The same if the table refers to itself.
    take_turns(
        &disk(),
        &[
            (0, "DROP INDEX i", "fine"),
            (0, "BEGIN", "fine"),
            (0, "SELECT * FROM p", "3 rows"),
            (1, "DROP INDEX j", "fine"),
            (
                0,
                "ALTER TABLE p ADD up INTEGER REFERENCES p (n)",
                "conflict",
            ),
        ],
    );
    take_turns(
        &disk(),
        &[
            (0, "CREATE TABLE q (id INTEGER PRIMARY KEY)", "fine"),
            (0, "BEGIN", "fine"),
            (0, "SELECT * FROM q", "0 rows"),
            (1, "CREATE TABLE r (q INTEGER REFERENCES q)", "fine"),
            (0, "DROP TABLE q", "conflict"),
            (0, "ROLLBACK", "fine"),
            (0, "BEGIN", "fine"),
            (0, "DROP TABLE r", "fine"),
            (0, "DROP TABLE q", "fine"),
            (1, "CREATE TABLE s (q INTEGER REFERENCES q)", "timeout"),
            (0, "COMMIT", "fine"),
            (
                1,
                "CREATE TABLE s (q INTEGER REFERENCES q)",
                "there is no table 'q'",
            ),
        ],
    );
}

/// What somebody else does to rows that refer to a changed or deleted one is waited
/// for, and noticed.
#[test]
fn actions_wait_for_others() {
    let disk = || {
        let disk = disk_with_references();
        let sql = "ALTER TABLE c DROP CONSTRAINT c_p_fkey; ALTER TABLE c ADD FOREIGN KEY (p) \
                   REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE; INSERT INTO c VALUES (3, 2)";
        session(&disk).execute_script(sql).unwrap();
        disk
    };
    for (sql, left) in [
        ("DELETE FROM p WHERE id = 2", "0 rows"),
        ("UPDATE p SET id = 9 WHERE id = 2", "2 rows"),
    ] {
        for (other, left) in [
            ("INSERT INTO c VALUES (4, 2)", left),
            ("UPDATE c SET p = 2 WHERE id = 2", left),
            ("UPDATE c SET p = 1 WHERE id = 3", "0 rows"),
            ("DELETE FROM c WHERE id = 3", "0 rows"),
        ] {
            let disk = disk();
            take_turns(
                &disk.fork(),
                &[
                    (0, "BEGIN", "fine"),
                    (0, "SELECT * FROM c", "3 rows"),
                    (1, other, "fine"),
                    (0, sql, "conflict"),
                ],
            );
            take_turns(
                &disk,
                &[
                    (0, "BEGIN", "fine"),
                    (0, other, "fine"),
                    (1, sql, "timeout"),
                    (0, "COMMIT", "fine"),
                    (1, sql, "fine"),
                    (1, "SELECT * FROM c WHERE p = 2", "0 rows"),
                    (1, "SELECT * FROM c WHERE p = 9", left),
                ],
            );
            assert_eq!(broken_references(&mut session(&disk)).unwrap(), 0);
        }
    }
}

/// A new rule is also right for the rows that others have committed meanwhile.
#[test]
fn new_rules_hold_for_rows_of_others() {
    let check = "ALTER TABLE c ADD CONSTRAINT few CHECK (id < 10)";
    let refer = "ALTER TABLE c ADD CONSTRAINT other FOREIGN KEY (p) REFERENCES p";
    for (rule, other, end) in [
        (check, "INSERT INTO c VALUES (10, 1)", "conflict"),
        (check, "UPDATE c SET id = 11 WHERE id = 1", "conflict"),
        (check, "INSERT INTO c VALUES (9, 1)", "fine"),
        (refer, "INSERT INTO c VALUES (3, 7)", "conflict"),
        (refer, "DELETE FROM p WHERE id = 1", "conflict"),
        (refer, "DELETE FROM p WHERE id = 2", "fine"),
    ] {
        let disk = disk_with_references();
        let sql = "ALTER TABLE c DROP CONSTRAINT c_p_fkey";
        session(&disk).execute(sql).unwrap();
        take_turns(
            &disk.fork(),
            &[
                (0, "BEGIN", "fine"),
                (0, rule, "fine"),
                (1, other, "fine"),
                (0, "COMMIT", end),
            ],
        );
        // The other way round, the other doesn't know the rule.
        let is_about_c = !other.contains(" p ") || rule == refer;
        take_turns(
            &disk,
            &[
                (0, "BEGIN", "fine"),
                (0, other, "fine"),
                (1, rule, "fine"),
                (0, "COMMIT", if is_about_c { "conflict" } else { "fine" }),
            ],
        );
    }
    // A foreign key that was dropped and added again isn't the same.
    take_turns(
        &disk_with_references(),
        &[
            (0, "BEGIN", "fine"),
            (0, "INSERT INTO c VALUES (5, 2)", "fine"),
            (1, "BEGIN", "fine"),
            (1, "ALTER TABLE c DROP CONSTRAINT c_p_fkey", "fine"),
            (1, "DELETE FROM p WHERE id = 2", "fine"),
            (1, "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p", "fine"),
            (1, "COMMIT", "fine"),
            (0, "COMMIT", "conflict"),
        ],
    );
    // A new column's default isn't right for the first row.
    take_turns(
        &disk_with_references(),
        &[
            (1, "DELETE FROM c", "fine"),
            (0, "BEGIN", "fine"),
            (
                0,
                "ALTER TABLE c ADD n INTEGER DEFAULT 0 CHECK (n > 0)",
                "fine",
            ),
            (1, "INSERT INTO c VALUES (1, 1)", "fine"),
            (0, "COMMIT", "conflict"),
        ],
    );
    // Without rows, it doesn't matter.
    take_turns(
        &disk_with_references(),
        &[
            (1, "DELETE FROM c", "fine"),
            (0, "BEGIN", "fine"),
            (
                0,
                "ALTER TABLE c ADD n INTEGER DEFAULT 9 REFERENCES p",
                "fine",
            ),
            (1, "INSERT INTO p VALUES (8, 1)", "fine"),
            (0, "COMMIT", "fine"),
        ],
    );
    // Two rules at once.
    take_turns(
        &disk_with_references(),
        &[
            (0, "BEGIN", "fine"),
            (0, "SELECT * FROM c", "2 rows"),
            (1, check, "fine"),
            (0, "ALTER TABLE c DROP CONSTRAINT c_p_fkey", "conflict"),
            (0, "ROLLBACK", "fine"),
            (0, "BEGIN", "fine"),
            (0, "ALTER TABLE c DROP CONSTRAINT few", "fine"),
            (1, "ALTER TABLE c DROP CONSTRAINT few", "timeout"),
            (
                1,
                "INSERT INTO c VALUES (20, 1)",
                "constraint violated: a row of table 'c' breaks the rule 'few': CHECK (id < 10)",
            ),
            (0, "COMMIT", "fine"),
            (1, "INSERT INTO c VALUES (20, 1)", "fine"),
        ],
    );
}

/// Programs add, change and remove rows that refer to each other, and the tables
/// with them. At no time does any of them see a reference to nothing.
#[test]
fn references_stay_right_while_programs_change_rows() {
    let counts = Mutex::new([0; 3]);
    for seed in 0..300 {
        let disk = disk_with_references();
        if seed % 2 == 0 {
            let mut db = session(&disk);
            db.execute("CREATE INDEX i ON c (p)").unwrap();
        }
        let action = match seed % 3 {
            0 => "",
            1 => "ON DELETE CASCADE ON UPDATE CASCADE",
            _ => "ON DELETE SET NULL ON UPDATE SET DEFAULT",
        };
        let change = format!(
            "ALTER TABLE c DROP CONSTRAINT c_p_fkey; ALTER TABLE c ADD FOREIGN KEY (p) \
             REFERENCES p {action}"
        );
        session(&disk).execute_script(&change).unwrap();
        interleave(&disk, seed, 3, |index, disk| {
            let mut random = Random::new(seed * 10 + index as u64);
            let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
            db.set_wait_limit(Some(Duration::from_secs(5)));
            db.build_rows = 2;
            for _ in 0..4 {
                let size = random.below(3) + 1;
                let is_open = random.below(2) == 0;
                let mut statements = Vec::new();
                for _ in 0..size {
                    let (a, b) = (random.below(4) + 1, random.below(4) + 1);
                    statements.push(match random.below(13) {
                        // Without a transaction, rows can be wrong in between.
                        12 if is_open => change.clone(),
                        12 => format!("REINDEX TABLE {}", if a < 3 { "c" } else { "p" }),
                        0..=2 => format!("INSERT INTO c VALUES ({}, {b})", random.below(50)),
                        3 => format!("UPDATE c SET p = {a} WHERE id < {}", random.below(50)),
                        4 => format!("DELETE FROM c WHERE p = {a}"),
                        5 | 6 => format!("DELETE FROM p WHERE id = {a}"),
                        7 => format!("UPDATE p SET id = {a} WHERE id = {b}"),
                        8 => "UPDATE p SET id = 5 - id".into(),
                        9 | 10 => format!("INSERT INTO p VALUES ({a}, 0) ON CONFLICT DO NOTHING"),
                        _ if !is_open => "ALTER TABLE c RENAME TO e".into(),
                        _ => format!(
                            "DROP TABLE c; CREATE TABLE c (id INTEGER PRIMARY KEY, p INTEGER \
                             REFERENCES p); INSERT INTO c SELECT id, id FROM p; \
                             INSERT INTO c VALUES ({}, {b}) ON CONFLICT DO NOTHING",
                            random.below(50)
                        ),
                    });
                }
                let mut result = Ok(());
                if is_open {
                    statements.insert(0, "BEGIN".into());
                    statements.push("COMMIT".into());
                }
                for sql in statements {
                    result = result.and_then(|()| db.execute_script(&sql));
                    if sql.ends_with("RENAME TO e") && result.is_ok() {
                        result = db.execute_script("ALTER TABLE e RENAME TO c");
                    }
                }
                let kind = match result {
                    Ok(()) => 0,
                    Err(Error::Conflict(_) | Error::Timeout) => 1,
                    // Another may have renamed or dropped the table.
                    Err(Error::Constraint(_) | Error::Semantic(_)) => 2,
                    Err(e) => panic!("seed {seed}: {e}"),
                };
                counts.lock().unwrap()[kind] += 1;
                if db.in_transaction() {
                    db.execute("ROLLBACK").unwrap();
                }
                match broken_references(&mut db) {
                    Ok(count) => assert_eq!(count, 0, "seed {seed}"),
                    Err(Error::Semantic(_)) => {}
                    Err(e) => panic!("seed {seed}: {e}"),
                }
            }
            db.close().unwrap();
        });
        let mut db = session(&disk);
        assert_eq!(broken_references(&mut db).unwrap(), 0, "seed {seed}");
        check_indexes(&mut db);
    }
    let counts = counts.into_inner().unwrap();
    assert!(counts.iter().all(|&count| count > 100), "{counts:?}");
}
