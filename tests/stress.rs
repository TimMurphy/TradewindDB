//! Stress tests in which several real programs use a database at once, and some
//! of them are killed.
//!
//! The programs are this test program itself, run again with an environment
//! variable that says what to do. `TRADEWIND_STRESS_SECONDS` sets how long each
//! test goes on, roughly.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tradewinddb::{Database, Error, QueryResult, Value};

/// Set for a program that a test has started, to one of the jobs below.
const JOB: &str = "TRADEWIND_STRESS_JOB";
const DATABASE: &str = "TRADEWIND_STRESS_DATABASE";
const NUMBER: &str = "TRADEWIND_STRESS_NUMBER";
const MILLISECONDS: &str = "TRADEWIND_STRESS_MILLISECONDS";

const PROGRAMS: usize = 5;
const SESSIONS: i64 = 2;
const ACCOUNTS: i64 = 6;
const BALANCE: i64 = 1000;

/// A program that hasn't ended this long after it should have is stuck.
const PATIENCE: Duration = Duration::from_secs(60);

/// How a program ends if one of its sessions has found a mistake. One that is
/// killed ends in another way on every platform.
const FAILED: i32 = 101;

/// SplitMix64. The order of events differs in each run anyway, so the seed does
/// too.
struct Random(u64);

impl Random {
    fn new(number: i64) -> Random {
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        Random(time.as_nanos() as u64 ^ (number as u64) << 48)
    }

    fn below(&mut self, limit: i64) -> i64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % limit as u64) as i64
    }
}

/// A folder for a test's files, deleted when dropped.
struct TempFolder(PathBuf);

impl TempFolder {
    fn new(name: &str) -> TempFolder {
        let name = format!("tradewind-stress-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        TempFolder(path)
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        // What a failed test leaves may help to find out why.
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

/// How long a test should go on.
fn duration() -> Duration {
    let seconds = std::env::var("TRADEWIND_STRESS_SECONDS");
    Duration::from_secs(seconds.map_or(4, |seconds| seconds.parse().unwrap()))
}

/// The programs that a test has started. They are killed if it fails.
struct Programs {
    running: Vec<Child>,
    started: i64,
}

impl Programs {
    fn new() -> Programs {
        Programs {
            running: Vec::new(),
            started: 0,
        }
    }

    fn start(&mut self, job: &str, database: &Path, time: Duration) {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "program", "--nocapture"])
            .env(JOB, job)
            .env(DATABASE, database)
            .env(NUMBER, self.started.to_string())
            .env(MILLISECONDS, time.as_millis().to_string())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        self.running.push(child);
        self.started += 1;
    }

    /// Kills a program, unless it has ended by itself, which it may only do
    /// without an error.
    fn kill(&mut self, index: usize) {
        let mut child = self.running.swap_remove(index);
        if let Some(status) = child.try_wait().unwrap() {
            assert!(status.success(), "a program failed");
            return;
        }
        child.kill().unwrap();
        // It may have failed just before.
        let status = child.wait().unwrap();
        assert_ne!(status.code(), Some(FAILED), "a program failed");
    }

    /// Fails if a program has failed.
    fn check(&mut self) {
        for child in &mut self.running {
            let status = child.try_wait().unwrap();
            assert!(status.is_none_or(|s| s.success()), "a program failed");
        }
    }

    /// Waits until all programs have ended by themselves, which should happen
    /// at `end`.
    fn finish(&mut self, end: Instant) {
        let deadline = end + PATIENCE;
        loop {
            // Any that has failed, not only the one that this waits for.
            self.check();
            let Some(child) = self.running.last_mut() else {
                break;
            };
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "a program failed");
                self.running.pop();
                continue;
            }
            assert!(Instant::now() < deadline, "a program is stuck");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Programs {
    fn drop(&mut self) {
        for child in &mut self.running {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Not a test, but what the programs that the tests start do.
#[test]
fn program() {
    let Ok(job) = std::env::var(JOB) else {
        return;
    };
    // Ends the program at once. Otherwise it would go on until its other session
    // has finished, and be killed before anybody knew that it had failed.
    let print = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        print(info);
        std::process::exit(FAILED);
    }));
    let database = PathBuf::from(std::env::var_os(DATABASE).unwrap());
    let number = |name| std::env::var(name).unwrap().parse::<i64>().unwrap();
    let end = Instant::now() + Duration::from_millis(number(MILLISECONDS) as u64);
    let first = number(NUMBER) * SESSIONS;
    std::thread::scope(|scope| {
        for session in first..first + SESSIONS {
            let (job, database) = (&job, &database);
            scope.spawn(move || match job.as_str() {
                "transfer" => make_transfers(database, session, end),
                "open" => open_and_close(database, session, end),
                // One session of each program.
                "index" if session % SESSIONS == 0 => create_and_drop(database, session, end),
                "index" => change_ships(database, session, end),
                "large" => change_documents(database, session, end),
                "define" if session % SESSIONS == 0 => alter_cargo(database, session, end),
                "define" => load_cargo(database, session, end),
                "rules" if session % SESSIONS == 0 => change_rules(database, session, end),
                "rules" => move_guests(database, session, end),
                _ => panic!("{job}"),
            });
        }
    });
}

fn open(path: &Path) -> Database {
    let mut db = Database::open(path).unwrap();
    // Nobody keeps a row for long, so more than this is a mistake.
    db.set_wait_limit(Some(PATIENCE / 2));
    db
}

fn numbers(db: &mut Database, sql: &str) -> Result<Vec<Vec<i64>>, Error> {
    let QueryResult::Rows { rows, .. } = db.execute(sql)? else {
        panic!("{sql}");
    };
    let number = |value: &Value| match value {
        Value::Integer(number) => *number,
        other => panic!("{other:?}"),
    };
    let rows = rows.iter().map(|row| row.iter().map(number).collect());
    Ok(rows.collect())
}

/// Where a session writes down what it was told is saved. The system keeps
/// that even if the program is killed.
fn report(database: &Path, session: i64) -> PathBuf {
    database.with_file_name(format!("report-{session}"))
}

fn confirm(report: &mut std::fs::File, number: i64) {
    report.write_all(format!("{number}\n").as_bytes()).unwrap();
}

/// What a session has confirmed: how many numbers, counting from 0.
fn confirmed(database: &Path, session: i64) -> i64 {
    let text = std::fs::read_to_string(report(database, session)).unwrap_or_default();
    // A line that is cut off isn't confirmed.
    let lines = text.split_inclusive('\n').filter(|l| l.ends_with('\n'));
    for (i, line) in lines.clone().enumerate() {
        assert_eq!(line.trim_end(), i.to_string());
    }
    lines.count() as i64
}

/// Moves amounts between accounts, and writes each transfer down in the
/// journal in the same transaction.
fn make_transfers(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(report(path, session))
        .unwrap();
    let mut number = 0;
    while Instant::now() < end {
        let mut db = open(path);
        for _ in 0..random.below(150) {
            if Instant::now() >= end {
                break;
            }
            while let Err(e) = transfer(&mut db, &mut random, session, number) {
                assert!(matches!(e, Error::Conflict(_)), "{e}");
                db.execute("ROLLBACK").unwrap();
            }
            confirm(&mut file, number);
            number += 1;
        }
        if random.below(20) == 0 {
            check_books(&mut db);
        }
        db.close().unwrap();
    }
}

fn transfer(
    db: &mut Database,
    random: &mut Random,
    session: i64,
    number: i64,
) -> Result<(), Error> {
    db.execute("BEGIN")?;
    let mut balances = HashMap::new();
    for account in numbers(db, "SELECT id, balance FROM accounts")? {
        assert!(balances.insert(account[0], account[1]).is_none());
    }
    let total: i64 = balances.values().sum();
    assert_eq!(
        (balances.len() as i64, total),
        (ACCOUNTS, ACCOUNTS * BALANCE)
    );
    let source = random.below(ACCOUNTS);
    let target = (source + 1 + random.below(ACCOUNTS - 1)) % ACCOUNTS;
    let amount = random.below(100) + 1;
    for (id, change) in [(source, -amount), (target, amount)] {
        let balance = balances[&id] + change;
        // The length varies, so that rows and pages get split and freed.
        let note = "x".repeat(random.below(900) as usize);
        if random.below(4) == 0 {
            db.execute(&format!("DELETE FROM accounts WHERE id = {id}"))?;
            db.execute(&format!(
                "INSERT INTO accounts VALUES ({id}, {balance}, '{note}')"
            ))?;
        } else {
            db.execute(&format!(
                "UPDATE accounts SET balance = {balance}, note = '{note}' WHERE id = {id}"
            ))?;
        }
    }
    db.execute(&format!(
        "INSERT INTO journal VALUES ({session}, {number}, {source}, {target}, {amount})"
    ))?;
    db.execute("COMMIT")?;
    Ok(())
}

/// Checks that the balances are what the transfers in the journal add up to.
/// Returns the numbers of each session's transfers.
fn check_books(db: &mut Database) -> HashMap<i64, HashSet<i64>> {
    db.execute("BEGIN").unwrap();
    let accounts = numbers(db, "SELECT id, balance FROM accounts").unwrap();
    let journal = numbers(db, "SELECT * FROM journal").unwrap();
    db.execute("COMMIT").unwrap();
    let mut expected: HashMap<i64, i64> = (0..ACCOUNTS).map(|id| (id, BALANCE)).collect();
    let mut transfers: HashMap<i64, HashSet<i64>> = HashMap::new();
    for entry in journal {
        let [session, number, source, target, amount] = entry[..] else {
            panic!("{entry:?}");
        };
        *expected.get_mut(&source).unwrap() -= amount;
        *expected.get_mut(&target).unwrap() += amount;
        let new = transfers.entry(session).or_default().insert(number);
        assert!(new, "transfer {number} of session {session} is there twice");
    }
    assert_eq!(accounts.len() as i64, ACCOUNTS);
    let accounts: HashMap<i64, i64> = accounts.iter().map(|a| (a[0], a[1])).collect();
    assert_eq!(accounts, expected);
    transfers
}

/// Checks that all that was confirmed is there, and nothing that can't be.
fn check_transfers(path: &Path, sessions: i64) -> i64 {
    let mut db = open(path);
    let transfers = check_books(&mut db);
    db.close().unwrap();
    let mut total = 0;
    for session in 0..sessions {
        let confirmed = confirmed(path, session);
        let found = transfers.get(&session).map_or(0, HashSet::len) as i64;
        // A program may have been killed after a commit, but before it wrote
        // that down.
        assert!(
            found == confirmed || found == confirmed + 1,
            "session {session} confirmed {confirmed} transfers, but {found} are there"
        );
        for number in 0..found {
            assert!(transfers[&session].contains(&number), "{session}: {number}");
        }
        total += found;
    }
    let found: usize = transfers.values().map(HashSet::len).sum();
    assert_eq!(found as i64, total);
    total
}

/// The files that should be gone once nobody has the database open.
fn leftovers(path: &Path) -> Vec<PathBuf> {
    let files = ["-log", "-log2", "-lock"].into_iter().map(|ending| {
        let mut file = path.as_os_str().to_owned();
        file.push(ending);
        PathBuf::from(file)
    });
    files.filter(|file| file.exists()).collect()
}

#[test]
fn killed_programs_lose_no_transfers() {
    let folder = TempFolder::new("transfers");
    let path = folder.0.join("bank.tradewind");
    let mut db = open(&path);
    db.execute("CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER, note TEXT)")
        .unwrap();
    db.execute(
        "CREATE TABLE journal \
         (session INTEGER, number INTEGER, source INTEGER, target INTEGER, amount INTEGER, \
         PRIMARY KEY (session, number))",
    )
    .unwrap();
    let mut insert = String::from("INSERT INTO accounts VALUES ");
    for id in 0..ACCOUNTS {
        let comma = if id == 0 { "" } else { ", " };
        write!(insert, "{comma}({id}, {BALANCE}, '')").unwrap();
    }
    db.execute(&insert).unwrap();
    db.close().unwrap();

    let mut random = Random::new(-1);
    let mut programs = Programs::new();
    let (mut kills, mut before) = (0, 0);
    const ROUNDS: u32 = 4;
    for round in 1..=ROUNDS {
        let end = Instant::now() + duration() / ROUNDS;
        let left = || end.saturating_duration_since(Instant::now());
        for _ in 0..PROGRAMS {
            programs.start("transfer", &path, left());
        }
        while !left().is_zero() {
            let pause = Duration::from_millis(random.below(200) as u64);
            std::thread::sleep(pause.min(left()));
            programs.check();
            if !left().is_zero() {
                programs.kill(random.below(PROGRAMS as i64) as usize);
                kills += 1;
                programs.start("transfer", &path, left());
            }
        }
        if round % 2 == 1 {
            // Nobody is left to clean up, so the next to open it recovers it.
            while !programs.running.is_empty() {
                programs.kill(0);
            }
        } else {
            // If the kills have left anybody waiting for ever, this fails.
            programs.finish(end);
        }
        let total = check_transfers(&path, programs.started * SESSIONS);
        // A slow computer may not get far in a short round.
        assert!(total >= before, "transfers are gone after round {round}");
        before = total;
        assert_eq!(leftovers(&path), [] as [PathBuf; 0]);
    }
    assert!(before > 0);
    println!("{before} transfers, {kills} programs killed while others went on");
}

/// Opens one of a few databases, which may not exist yet, adds a row and closes
/// it again, and sometimes compacts or copies it in between. Often nobody else
/// has it open then, or somebody is just about to open or close it.
fn open_and_close(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    for number in 0.. {
        if Instant::now() >= end {
            break;
        }
        // New ones every now and then, at about the same time for everybody.
        // With few sessions for each, one of them is often the last to close.
        let left = end.saturating_duration_since(Instant::now());
        let (time, which) = (left.as_millis() / 250, random.below(4));
        let path = path.with_extension(format!("{time}-{which}.tradewind"));
        let mut db = open(&path);
        match db.execute("CREATE TABLE t (session INTEGER, number INTEGER)") {
            // Somebody else was faster.
            Ok(_) | Err(Error::Semantic(_) | Error::Conflict(_)) => {}
            Err(e) => panic!("{e}"),
        }
        for _ in 0..random.below(3) + 1 {
            db.execute(&format!("INSERT INTO t VALUES ({session}, {number})"))
                .unwrap();
        }
        let sql = format!("SELECT number FROM t WHERE session = {session}");
        let found = numbers(&mut db, &sql).unwrap();
        assert!(found.contains(&vec![number]), "{number} is missing");
        match random.below(3) {
            // Works only if nobody else has it open, and nobody can open it
            // before it is done.
            0 => match db.compact() {
                Ok(()) | Err(Error::InUse) => {}
                Err(e) => panic!("{e}"),
            },
            1 => {
                let copy = path.with_extension(format!("{session}.copy"));
                db.back_up(&copy).unwrap();
                let mut copied = open(&copy);
                let found = numbers(&mut copied, &sql).unwrap();
                assert!(found.contains(&vec![number]), "{number} isn't in the copy");
                copied.close().unwrap();
                std::fs::remove_file(&copy).unwrap();
            }
            _ => {}
        }
        let found = numbers(&mut db, &sql).unwrap();
        assert!(found.contains(&vec![number]), "{number} is gone");
        db.close().unwrap();
    }
}

#[test]
fn programs_open_and_close_at_the_same_time() {
    let folder = TempFolder::new("open");
    let path = folder.0.join("shared");
    let mut programs = Programs::new();
    let end = Instant::now() + duration();
    for _ in 0..PROGRAMS {
        programs.start("open", &path, duration());
    }
    programs.finish(end);
    let mut databases = 0;
    for entry in std::fs::read_dir(&folder.0).unwrap() {
        let path = entry.unwrap().path();
        // The last to close each of them has removed everything else.
        assert!(
            path.extension().is_some_and(|e| e == "tradewind"),
            "{path:?}"
        );
        let mut db = open(&path);
        assert!(!numbers(&mut db, "SELECT * FROM t").unwrap().is_empty());
        databases += 1;
    }
    assert!(databases > 1, "{databases}");
}

/// More than are added to an index in one commit, so that programs get killed
/// between the commits of a build.
const SHIPS: i64 = 15_000;
const PORTS: i64 = 500;

/// Names of indexes, and what they are made with. No two ships have the same
/// name, unless one was given the name of another.
const INDEXES: [(&str, &str); 3] = [
    ("ports", "INDEX ports ON ships (port, id)"),
    ("places", "UNIQUE INDEX places ON ships (port, name, id)"),
    ("names", "UNIQUE INDEX names ON ships (name)"),
];

/// Creates and drops indexes.
fn create_and_drop(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    let mut db = open(path);
    while Instant::now() < end {
        let (name, definition) = INDEXES[random.below(3) as usize];
        let sql = match random.below(4) {
            0 => format!("DROP INDEX {name}"),
            1 => format!("REINDEX INDEX {name}"),
            _ => format!("CREATE {definition}"),
        };
        match db.execute(&sql) {
            // It is there already, or isn't there.
            Ok(_) | Err(Error::Semantic(_)) => {}
            Err(Error::Constraint(_)) if name == "names" => {}
            Err(e) => panic!("{sql}: {e}"),
        }
        if random.below(10) == 0 {
            db.close().unwrap();
            db = open(path);
        }
    }
    db.close().unwrap();
}

/// Changes ships, and checks that it finds them again.
fn change_ships(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    let mut db = open(path);
    while Instant::now() < end {
        let (id, port) = (random.below(SHIPS), random.below(PORTS));
        // Sometimes the name of another ship, which only fits without the index
        // on names.
        let name = match random.below(40) {
            0 => random.below(SHIPS),
            _ => id,
        };
        let transaction = [
            "BEGIN".to_string(),
            format!("DELETE FROM ships WHERE id = {id}"),
            format!("INSERT INTO ships VALUES ({id}, {port}, 'ship {name}')"),
            format!("UPDATE ships SET name = 'ship {id}' WHERE id = {id} AND port = {port}"),
            "COMMIT".to_string(),
        ];
        let single =
            format!("UPDATE ships SET port = {port}, name = 'ship {name}' WHERE id = {id}");
        let statements = match random.below(2) {
            0 => &transaction[..],
            _ => std::slice::from_ref(&single),
        };
        let result = statements
            .iter()
            .try_for_each(|sql| db.execute(sql).map(|_| ()));
        match result {
            Ok(()) => {}
            Err(Error::Constraint(_)) => assert_ne!(name, id),
            Err(Error::Conflict(_)) => assert!(db.in_transaction()),
            Err(e) => panic!("{e}"),
        }
        if db.in_transaction() {
            db.execute("ROLLBACK").unwrap();
        }
        // In one snapshot, which the index on ports may be in or not.
        db.execute("BEGIN").unwrap();
        let mut find = |condition: &str| {
            let sql = format!("SELECT id FROM ships WHERE port = {port}{condition}");
            let mut found = numbers(&mut db, &sql).unwrap();
            found.sort_unstable();
            found
        };
        let by_port = find("");
        if random.below(5) == 0 {
            // No index fits this.
            assert_eq!(by_port, find(" OR 1 = 2"), "port {port}");
        }
        db.execute("COMMIT").unwrap();
    }
    db.close().unwrap();
}

/// Checks that lookups through the indexes find what is there, and that no
/// index is left unfinished.
fn check_ships(path: &Path) {
    let mut db = open(path);
    let QueryResult::Rows { rows, .. } = db.execute("SELECT id, port, name FROM ships").unwrap()
    else {
        panic!();
    };
    assert_eq!(rows.len() as i64, SHIPS);
    let mut ports: HashMap<i64, HashSet<i64>> = HashMap::new();
    let mut ids = HashSet::new();
    let mut names = HashSet::new();
    for row in rows {
        let [Value::Integer(id), Value::Integer(port), Value::Text(name)] = &row[..] else {
            panic!("{row:?}");
        };
        assert!(ids.insert(*id), "ship {id} is there twice");
        ports.entry(*port).or_default().insert(*id);
        names.insert(name.clone());
    }
    let unique = names.len() as i64 == SHIPS;

    // Nobody builds an index any more, so nobody has its name.
    db.set_wait_limit(Some(Duration::ZERO));
    let drop_all = |db: &mut Database| {
        for (name, _) in INDEXES {
            let result = db.execute(&format!("DROP INDEX {name}"));
            assert!(
                matches!(result, Ok(_) | Err(Error::Semantic(_))),
                "{result:?}"
            );
        }
    };
    let check = |db: &mut Database| {
        for port in 0..PORTS {
            let sql = format!("SELECT id FROM ships WHERE port = {port}");
            let found = numbers(db, &sql).unwrap();
            let expected = ports.get(&port).cloned().unwrap_or_default();
            assert_eq!(found.len(), expected.len(), "port {port}");
            assert!(
                found.iter().all(|row| expected.contains(&row[0])),
                "port {port}"
            );
        }
    };
    // Whichever are there already are checked as the programs left them.
    let ports_indexed = db.execute("CREATE INDEX ports ON ships (port, id)");
    assert!(
        matches!(ports_indexed, Ok(_) | Err(Error::Semantic(_))),
        "{ports_indexed:?}"
    );
    check(&mut db);
    assert_eq!(db.check().unwrap(), []);
    match db.execute("CREATE UNIQUE INDEX names ON ships (name)") {
        // It is there now, or was already.
        Ok(_) | Err(Error::Semantic(_)) => assert!(unique, "two ships have the same name"),
        Err(Error::Constraint(_)) => assert!(!unique, "no two ships have the same name"),
        Err(e) => panic!("{e}"),
    }
    for name in names.iter().step_by(50) {
        let sql = format!("SELECT id FROM ships WHERE name = '{name}'");
        let found = numbers(&mut db, &sql).unwrap();
        assert!(!found.is_empty() && (!unique || found.len() == 1), "{name}");
    }
    let places = db.execute("CREATE UNIQUE INDEX places ON ships (port, name, id)");
    assert!(
        matches!(places, Ok(_) | Err(Error::Semantic(_))),
        "{places:?}"
    );
    db.execute("DROP INDEX ports").unwrap();
    check(&mut db);
    drop_all(&mut db);
    db.close().unwrap();
}

#[test]
fn killed_programs_leave_indexes_right() {
    let folder = TempFolder::new("indexes");
    let path = folder.0.join("ships.tradewind");
    let mut db = open(&path);
    db.execute("CREATE TABLE ships (id INTEGER PRIMARY KEY, port INTEGER, name TEXT)")
        .unwrap();
    let ships: Vec<_> = (0..SHIPS)
        .map(|id| format!("({id}, {}, 'ship {id}')", id * 7 % PORTS))
        .collect();
    db.execute(&format!("INSERT INTO ships VALUES {}", ships.join(", ")))
        .unwrap();
    db.close().unwrap();

    let mut random = Random::new(-2);
    let mut programs = Programs::new();
    const ROUNDS: u32 = 2;
    for round in 1..=ROUNDS {
        let end = Instant::now() + duration() / ROUNDS;
        let left = || end.saturating_duration_since(Instant::now());
        for _ in 0..3 {
            programs.start("index", &path, left());
        }
        while !left().is_zero() {
            let pause = Duration::from_millis(random.below(400) as u64);
            std::thread::sleep(pause.min(left()));
            programs.check();
            if !left().is_zero() {
                programs.kill(random.below(3) as usize);
                programs.start("index", &path, left());
            }
        }
        if round % 2 == 1 {
            while !programs.running.is_empty() {
                programs.kill(0);
            }
        } else {
            programs.finish(end);
        }
        check_ships(&path);
        assert_eq!(leftovers(&path), [] as [PathBuf; 0]);
    }
}

const DOCUMENTS: i64 = 40;
const MOST_BYTES: i64 = 60_000;

/// What a document with this seed has to have. Every other one can be compressed.
fn document(seed: i64, length: i64) -> String {
    let mut random = Random(seed as u64);
    let mut text = String::with_capacity(length as usize + 20);
    while text.len() < length as usize {
        let number = match seed % 2 {
            0 => random.below(i64::MAX),
            _ => random.below(20),
        };
        write!(text, "{number} ").unwrap();
    }
    text.truncate(length as usize);
    text
}

/// A seed and a length, of which many are near the limits for how to store it.
fn random_document(random: &mut Random) -> (i64, i64) {
    let length = match random.below(3) {
        0 => random.below(MOST_BYTES),
        1 => 900 + random.below(200),
        _ => random.below(3000),
    };
    (random.below(1 << 40), length)
}

/// Each row says what its large values have to be, so a mix of two versions, or of
/// two rows, would be noticed.
fn check_documents(db: &mut Database, condition: &str) -> usize {
    let sql = format!("SELECT seed, length, data, note FROM documents {condition}");
    let mut count = 0;
    for row in db.query(&sql, &[]).unwrap() {
        let row = row.unwrap();
        let (seed, length) = (row.get(0).unwrap(), row.get(1).unwrap());
        let expected = document(seed, length);
        assert!(row.get::<&[u8]>(2).unwrap() == expected.as_bytes());
        let note = document(seed + 1, length / 3);
        assert!(row.get::<&str>(3).unwrap() == note);
        count += 1;
    }
    count
}

/// Changes, replaces and reads documents.
fn change_documents(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    let mut db = open(path);
    while Instant::now() < end {
        let id = random.below(DOCUMENTS);
        let (seed, length) = random_document(&mut random);
        let (data, note) = (document(seed, length), document(seed + 1, length / 3));
        let values = [
            id.into(),
            seed.into(),
            length.into(),
            data.as_bytes().into(),
            note.into(),
        ];
        let update = "UPDATE documents SET seed = ?2, length = ?3, data = ?4, note = ?5
            WHERE id = ?1";
        let result = match random.below(8) {
            0 => {
                let count = check_documents(&mut db, "");
                assert_eq!(count as i64, DOCUMENTS);
                Ok(())
            }
            1 | 2 => {
                assert_eq!(check_documents(&mut db, &format!("WHERE id = {id}")), 1);
                Ok(())
            }
            // The large values stay where they are.
            3 => db
                .execute("UPDATE documents SET changes = changes + 1 WHERE id % 8 = 3")
                .map(|_| ()),
            4 => db.execute("BEGIN").and_then(|_| {
                db.execute_with("DELETE FROM documents WHERE id = ?", &values[..1])?;
                let insert = "INSERT INTO documents VALUES (?, ?, ?, ?, ?, 0)";
                db.execute_with(insert, &values)?;
                db.execute("COMMIT").map(|_| ())
            }),
            5 => db.execute("BEGIN").and_then(|_| {
                db.execute_with(update, &values)?;
                db.execute("ROLLBACK").map(|_| ())
            }),
            _ => db.execute_with(update, &values).map(|_| ()),
        };
        match result {
            Ok(()) => {}
            Err(Error::Conflict(_)) => assert!(db.in_transaction()),
            Err(e) => panic!("{e}"),
        }
        if db.in_transaction() {
            db.execute("ROLLBACK").unwrap();
        }
        if random.below(50) == 0 {
            db.close().unwrap();
            db = open(path);
        }
    }
    db.close().unwrap();
}

#[test]
fn killed_programs_leave_large_values_whole() {
    let folder = TempFolder::new("large");
    let path = folder.0.join("documents.tradewind");
    let mut db = open(&path);
    db.execute(
        "CREATE TABLE documents (id INTEGER PRIMARY KEY, seed INTEGER, length INTEGER, \
         data BLOB, note TEXT, changes INTEGER)",
    )
    .unwrap();
    for id in 0..DOCUMENTS {
        db.execute_with(
            "INSERT INTO documents VALUES (?, 0, 0, X'', '', 0)",
            &[id.into()],
        )
        .unwrap();
    }
    db.close().unwrap();

    let mut random = Random::new(-3);
    let mut programs = Programs::new();
    const ROUNDS: u32 = 2;
    for round in 1..=ROUNDS {
        let end = Instant::now() + duration() / ROUNDS;
        let left = || end.saturating_duration_since(Instant::now());
        for _ in 0..3 {
            programs.start("large", &path, left());
        }
        while !left().is_zero() {
            let pause = Duration::from_millis(random.below(300) as u64);
            std::thread::sleep(pause.min(left()));
            programs.check();
            if !left().is_zero() {
                programs.kill(random.below(3) as usize);
                programs.start("large", &path, left());
            }
        }
        if round % 2 == 1 {
            while !programs.running.is_empty() {
                programs.kill(0);
            }
        } else {
            programs.finish(end);
        }
        let mut db = open(&path);
        assert_eq!(check_documents(&mut db, "") as i64, DOCUMENTS);
        db.close().unwrap();
        assert_eq!(leftovers(&path), [] as [PathBuf; 0]);
        // The pages of values that are gone are used again.
        let size = std::fs::metadata(&path).unwrap().len();
        let most = 2 * DOCUMENTS * MOST_BYTES;
        assert!(size < most as u64, "the file has {size} bytes");
    }
}

const CARGO: &str = "CREATE TABLE cargo (id INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \
                     session INTEGER, number INTEGER)";

/// Reads `cargo` in one snapshot, whatever columns it has by then. The numbers of
/// each session have to be there from 0 on, each once. Returns how many there are.
fn check_cargo(db: &mut Database) -> Result<HashMap<i64, i64>, Error> {
    let QueryResult::Rows { columns, rows } = db.execute("SELECT * FROM cargo ORDER BY id")? else {
        panic!();
    };
    let mut counts = HashMap::new();
    for row in &rows {
        let mut numbers = HashMap::new();
        for (column, value) in columns.iter().zip(row) {
            match (column.as_str(), value) {
                ("five", Value::Integer(5)) => {}
                ("text", Value::Text(text)) => assert_eq!(text, &"text".repeat(100)),
                (name, Value::Integer(number)) => _ = numbers.insert(name, *number),
                _ => panic!("{column}: {value:?}"),
            }
        }
        // A session gets larger and larger numbers for its rows.
        let count: &mut i64 = counts.entry(numbers["session"]).or_default();
        assert_eq!(numbers["number"], *count, "{numbers:?}");
        *count += 1;
    }
    Ok(counts)
}

/// Adds rows to a table whose definition changes all the time, and writes each
/// down in the session's report.
fn load_cargo(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    let mut report_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(report(path, session))
        .unwrap();
    let mut db = open(path);
    let mut number = 0;
    while Instant::now() < end {
        let insert = |number| {
            format!("INSERT INTO cargo (session, number) VALUES ({session}, {number}) RETURNING id")
        };
        if random.below(2) == 0 {
            numbers(&mut db, &insert(number)).unwrap();
            number += 1;
            confirm(&mut report_file, number - 1);
        } else {
            let count = 1 + random.below(4);
            let statements = (number..number + count).map(insert);
            let result = db.execute("BEGIN").and_then(|_| {
                for sql in statements {
                    db.execute(&sql)?;
                }
                db.execute("COMMIT")
            });
            match result {
                Ok(_) => {
                    (number..number + count).for_each(|n| confirm(&mut report_file, n));
                    number += count;
                }
                // Somebody has altered the table meanwhile.
                Err(Error::Conflict(_)) => _ = db.execute("ROLLBACK").unwrap(),
                Err(e) => panic!("{e}"),
            }
        }
        if random.below(20) == 0 {
            check_cargo(&mut db).unwrap();
        }
    }
    db.close().unwrap();
}

/// Alters the table, and creates and drops others.
fn alter_cargo(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    let mut db = open(path);
    let add_text = format!(
        "ALTER TABLE cargo ADD text TEXT DEFAULT '{}'",
        "text".repeat(100)
    );
    let fill = format!(
        "INSERT INTO crates SELECT id, '{}' FROM cargo",
        "x".repeat(5000)
    );
    while Instant::now() < end {
        let statements: &[&str] = match random.below(8) {
            0 => &["ALTER TABLE cargo ADD five INTEGER DEFAULT 5 NOT NULL"],
            1 => &["ALTER TABLE cargo DROP five"],
            2 => &[&add_text],
            3 => &["ALTER TABLE cargo DROP text"],
            // Nobody else sees it without its name.
            4 => &[
                "BEGIN",
                "ALTER TABLE cargo RENAME TO freight",
                "ALTER TABLE freight RENAME number TO n",
                "ALTER TABLE freight RENAME n TO number",
                "ALTER TABLE freight RENAME TO cargo",
                "COMMIT",
            ],
            5 => &["CREATE TABLE IF NOT EXISTS crates (id INTEGER UNIQUE, text TEXT)"],
            6 => &["BEGIN", "DELETE FROM crates", &fill, "COMMIT"],
            _ => &["DROP TABLE IF EXISTS crates"],
        };
        let result = statements
            .iter()
            .try_for_each(|sql| db.execute(sql).map(|_| ()));
        match result {
            // A column or table is there already, or isn't there.
            Ok(()) | Err(Error::Semantic(_)) => {}
            // Dropped columns count too, and there have been 1,600.
            Err(Error::Limit(_)) => assert!(statements[0].contains(" ADD ")),
            Err(Error::Conflict(_)) => assert!(statements.len() > 1),
            Err(e) => panic!("{statements:?}: {e}"),
        }
        if db.in_transaction() {
            db.execute("ROLLBACK").unwrap();
        }
        // Lets the others finish a transaction now and then.
        std::thread::sleep(Duration::from_millis(random.below(20) as u64));
    }
    db.close().unwrap();
}

#[test]
fn killed_programs_leave_altered_tables_right() {
    let folder = TempFolder::new("definitions");
    let path = folder.0.join("cargo.tradewind");
    let mut db = open(&path);
    db.execute(CARGO).unwrap();
    db.close().unwrap();

    let mut random = Random::new(-4);
    let mut programs = Programs::new();
    const ROUNDS: u32 = 2;
    for round in 1..=ROUNDS {
        let end = Instant::now() + duration() / ROUNDS;
        let left = || end.saturating_duration_since(Instant::now());
        for _ in 0..3 {
            programs.start("define", &path, left());
        }
        while !left().is_zero() {
            let pause = Duration::from_millis(random.below(400) as u64);
            std::thread::sleep(pause.min(left()));
            programs.check();
            if !left().is_zero() {
                programs.kill(random.below(3) as usize);
                programs.start("define", &path, left());
            }
        }
        if round % 2 == 1 {
            while !programs.running.is_empty() {
                programs.kill(0);
            }
        } else {
            programs.finish(end);
        }
        let mut db = open(&path);
        let counts = check_cargo(&mut db).unwrap();
        let mut total = 0;
        for session in 0..programs.started * SESSIONS {
            let count = counts.get(&session).copied().unwrap_or(0);
            let confirmed = confirmed(&path, session);
            // The last transaction may not have been written down any more.
            assert!(
                (confirmed..=confirmed + 4).contains(&count),
                "session {session}"
            );
            total += count;
        }
        assert!(total > 20, "{total}");
        // Every row is found by its key too.
        let found = numbers(
            &mut db,
            "SELECT COUNT(*) FROM cargo a JOIN cargo b ON a.id = b.id",
        );
        assert_eq!(found.unwrap(), [[total]]);
        db.close().unwrap();
        assert_eq!(leftovers(&path), [] as [PathBuf; 0]);
    }
}

const HOTELS: i64 = 8;

/// Each stay is counted in `counts` by the transaction that changes it.
const GUESTS: &str = "
    CREATE TABLE hotels (id INTEGER PRIMARY KEY);
    CREATE TABLE stays (
        id INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
        hotel INTEGER NOT NULL REFERENCES hotels ON DELETE CASCADE ON UPDATE CASCADE,
        nights INTEGER CHECK (nights > 0)
    );
    CREATE INDEX by_hotel ON stays (hotel);
    CREATE TABLE counts (
        hotel INTEGER PRIMARY KEY REFERENCES hotels ON DELETE CASCADE ON UPDATE CASCADE,
        nights INTEGER NOT NULL
    );
    CREATE VIEW sums AS SELECT hotel, SUM(nights) AS nights FROM stays GROUP BY hotel;
";

/// What is wrong in one snapshot: stays without a hotel, and hotels whose nights aren't
/// counted right. Somebody may just have dropped the view.
const WRONG: &str = "
    SELECT id FROM stays WHERE hotel NOT IN (SELECT id FROM hotels)
    UNION ALL
    SELECT c.hotel FROM counts c LEFT JOIN sums s USING (hotel)
    WHERE c.nights <> COALESCE(s.nights, 0)
    UNION ALL
    SELECT hotel FROM sums WHERE hotel NOT IN (SELECT hotel FROM counts)
";

/// Adds, changes and removes stays, together with their counts.
fn move_guests(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    let mut db = open(path);
    while Instant::now() < end {
        let (hotel, nights) = (random.below(HOTELS), 1 + random.below(9));
        let count = |hotel, nights| {
            format!(
                "INSERT INTO counts VALUES ({hotel}, {nights}) ON CONFLICT (hotel) \
                 DO UPDATE SET nights = counts.nights + excluded.nights"
            )
        };
        let result = match random.below(6) {
            0 => db.execute(&format!("DELETE FROM hotels WHERE id = {hotel}")),
            1 => db.execute(&format!(
                "INSERT INTO hotels VALUES ({hotel}) ON CONFLICT DO NOTHING"
            )),
            2 => db.execute(&format!(
                "UPDATE hotels SET id = {hotel} WHERE id = {}",
                random.below(HOTELS)
            )),
            3 => db.transaction(|db| {
                let sql = format!(
                    "DELETE FROM stays WHERE id IN (SELECT id FROM stays WHERE hotel = {hotel} \
                     ORDER BY id LIMIT 3) RETURNING nights"
                );
                let gone: i64 = numbers(db, &sql)?.iter().map(|row| row[0]).sum();
                db.execute(&format!(
                    "UPDATE counts SET nights = nights - {gone} WHERE hotel = {hotel}"
                ))
            }),
            _ => db.transaction(|db| {
                db.execute(&format!(
                    "INSERT INTO stays (hotel, nights) VALUES ({hotel}, {nights}), ({hotel}, 1)"
                ))?;
                db.execute(&count(hotel, nights + 1))
            }),
        };
        match result {
            // There is no such hotel, or one with that number already.
            Ok(_) | Err(Error::Constraint(_)) => {}
            Err(e) => panic!("{e}"),
        }
        if random.below(10) == 0 {
            check_guests(&mut db);
        }
    }
    db.close().unwrap();
}

fn check_guests(db: &mut Database) {
    match numbers(db, WRONG) {
        Ok(wrong) => assert!(wrong.is_empty(), "{wrong:?}"),
        Err(Error::Semantic(e)) => assert_eq!(e, "there is no table 'sums'"),
        Err(e) => panic!("{e}"),
    }
}

/// Takes rules and the view away, and puts them back. Writes each change down.
fn change_rules(path: &Path, session: i64, end: Instant) {
    let mut random = Random::new(session);
    let mut report_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(report(path, session))
        .unwrap();
    let mut db = open(path);
    let mut count = 0;
    while Instant::now() < end {
        let statements: &[&str] = match random.below(5) {
            0 => &[
                "ALTER TABLE stays DROP CONSTRAINT stays_hotel_fkey",
                "ALTER TABLE stays ADD FOREIGN KEY (hotel) REFERENCES hotels \
                 ON DELETE CASCADE ON UPDATE CASCADE",
            ],
            1 => &[
                "ALTER TABLE stays DROP CONSTRAINT stays_nights_check",
                "ALTER TABLE stays ADD CHECK (nights > 0)",
            ],
            2 => &["DROP VIEW sums"],
            3 => &[
                "CREATE VIEW sums AS SELECT hotel, SUM(nights) AS nights FROM stays GROUP BY hotel",
            ],
            _ => &[
                "ALTER TABLE stays RENAME nights TO days",
                "ALTER TABLE stays RENAME TO visits",
                "ALTER TABLE visits RENAME days TO nights",
                "ALTER TABLE visits RENAME TO stays",
            ],
        };
        if random.below(5) == 0 {
            let table = ["hotels", "stays"][random.below(2) as usize];
            db.execute(&format!("REINDEX TABLE {table}")).unwrap();
        }
        // Others change the tables all the time, so this may not get through.
        db.execute("BEGIN").unwrap();
        let result = statements
            .iter()
            .chain(&["COMMIT"])
            .try_for_each(|sql| db.execute(sql).map(|_| ()));
        match result {
            Ok(()) => {
                confirm(&mut report_file, count);
                count += 1;
            }
            Err(Error::Conflict(_)) => {}
            // The view is there already, or isn't there.
            Err(Error::Semantic(_)) if statements[0].contains(" VIEW ") => {}
            Err(e) => panic!("{statements:?}: {e}"),
        }
        if db.in_transaction() {
            db.execute("ROLLBACK").unwrap();
        }
        check_guests(&mut db);
        std::thread::sleep(Duration::from_millis(random.below(20) as u64));
    }
    db.close().unwrap();
}

#[test]
fn killed_programs_break_no_rules() {
    let folder = TempFolder::new("rules");
    let path = folder.0.join("guests.tradewind");
    let mut db = open(&path);
    db.execute_script(GUESTS).unwrap();
    db.close().unwrap();

    let mut random = Random::new(-5);
    let mut programs = Programs::new();
    const ROUNDS: u32 = 2;
    for round in 1..=ROUNDS {
        let end = Instant::now() + duration() / ROUNDS;
        let left = || end.saturating_duration_since(Instant::now());
        for _ in 0..3 {
            programs.start("rules", &path, left());
        }
        while !left().is_zero() {
            let pause = Duration::from_millis(random.below(400) as u64);
            std::thread::sleep(pause.min(left()));
            programs.check();
            if !left().is_zero() {
                programs.kill(random.below(3) as usize);
                programs.start("rules", &path, left());
            }
        }
        if round % 2 == 1 {
            while !programs.running.is_empty() {
                programs.kill(0);
            }
        } else {
            programs.finish(end);
        }
        let mut db = open(&path);
        db.execute("CREATE VIEW IF NOT EXISTS sums AS SELECT hotel, SUM(nights) AS nights FROM stays GROUP BY hotel")
            .unwrap();
        check_guests(&mut db);
        // The index finds the same rows as reading the whole table.
        let stays = numbers(&mut db, "SELECT hotel, id FROM stays ORDER BY hotel, id").unwrap();
        for hotel in 0..HOTELS {
            let sql = format!("SELECT hotel, id FROM stays WHERE hotel = {hotel} ORDER BY id");
            let found = numbers(&mut db, &sql).unwrap();
            let expected = stays.iter().filter(|row| row[0] == hotel);
            assert!(found.iter().eq(expected), "{hotel}: {found:?} of {stays:?}");
        }
        // All rules are still there, and work.
        let statements = [
            ("DELETE FROM hotels", true),
            ("INSERT INTO hotels VALUES (1), (2)", true),
            ("INSERT INTO hotels VALUES (2)", false),
            ("INSERT INTO counts VALUES (1, 3)", true),
            ("INSERT INTO counts VALUES (3, 3)", false),
            ("INSERT INTO stays (hotel, nights) VALUES (1, 3)", true),
            ("INSERT INTO stays (hotel, nights) VALUES (3, 3)", false),
            ("INSERT INTO stays (hotel, nights) VALUES (1, 0)", false),
            ("UPDATE hotels SET id = 5 WHERE id = 1", true),
        ];
        for (sql, is_right) in statements {
            match db.execute(sql) {
                Ok(_) => assert!(is_right, "{sql}"),
                Err(Error::Constraint(_)) => assert!(!is_right, "{sql}"),
                Err(e) => panic!("{sql}: {e}"),
            }
        }
        let left = numbers(
            &mut db,
            "SELECT (SELECT SUM(hotel * nights) FROM stays), (SELECT SUM(hotel * nights) FROM counts)",
        );
        assert_eq!(left.unwrap(), [[15, 15]]);
        check_guests(&mut db);
        // None of the numbers before was given twice, so this is how many there were.
        let last = numbers(&mut db, "SELECT MAX(id) FROM stays").unwrap()[0][0];
        assert!(last > 20, "{last}");
        let changes: i64 = (0..programs.started * SESSIONS)
            .map(|session| confirmed(&path, session))
            .sum();
        assert!(changes > 0);
        db.close().unwrap();
        assert_eq!(leftovers(&path), [] as [PathBuf; 0]);
    }
}
