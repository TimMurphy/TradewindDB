//! Tests that crashes, disk errors and damage never lose committed data.
//!
//! They run a workload on a simulated disk, once for each operation that the
//! disk does, and make something go wrong at that operation.

use std::sync::atomic::{AtomicU32, Ordering};

use crate::changes::tests::try_check_indexes;
use crate::storage::checksum::crc32c;
use crate::storage::disk::{Disk, FileId, LOGS};
use crate::storage::pager::{PAGE_SIZE, seal};
use crate::testing::Random;
use crate::testing::program_tests::begin_build;
use crate::testing::sim_disk::{Fault, SimDisk, Survival};
use crate::{Database, Error, QueryResult, Result, Value};

/// Small enough that the workload gets to a checkpoint a few times.
const CHECKPOINT_SIZE: u64 = 30_000;

/// In place of a statement, this compacts the database, which has to be open only once.
const COMPACT: &str = ".compact";

/// One step of a workload.
enum Step {
    /// Statements that make up one commit.
    Commit(Vec<String>),
    /// Close the database and open it again.
    Reopen,
    /// Take a snapshot in another session, so that the log can't be copied and
    /// both get used.
    Hold,
    /// Close that session.
    Release,
}

fn insert(table: &str, ids: std::ops::Range<i64>, size: usize) -> Step {
    let text = "x".repeat(size);
    let rows: Vec<_> = ids.map(|id| format!("({id}, '{text}')")).collect();
    Step::Commit(vec![format!(
        "INSERT INTO {table} VALUES {}",
        rows.join(", ")
    )])
}

/// Creates tables and fills them, with commits of one page and of many.
fn workload() -> Vec<Step> {
    let create = |table: &str| {
        Step::Commit(vec![format!(
            "CREATE TABLE {table} (id INTEGER NOT NULL, name TEXT)"
        )])
    };
    let transaction = |steps: Vec<Step>| {
        let mut statements = vec!["BEGIN".to_string()];
        for step in steps {
            match step {
                Step::Commit(inner) => statements.extend(inner),
                _ => unreachable!(),
            }
        }
        statements.push("COMMIT".into());
        Step::Commit(statements)
    };
    let sql = |sql: &str| Step::Commit(vec![sql.to_string()]);
    let long = "y".repeat(950);
    vec![
        create("a"),
        insert("a", 0..1, 10),
        insert("a", 1..3, 900),
        insert("a", 3..15, 900),
        transaction(vec![
            insert("a", 40..42, 500),
            create("b"),
            insert("b", 0..1, 10),
            insert("a", 42..50, 500),
        ]),
        sql(COMPACT),
        Step::Reopen,
        insert("b", 1..12, 800),
        Step::Hold,
        insert("a", 15..16, 10),
        insert("a", 16..40, 700),
        transaction(vec![insert("b", 12..13, 10), insert("a", 50..51, 10)]),
        // Rows that get longer split pages, and pages left empty are reused.
        sql(&format!(
            "UPDATE a SET id = -id, name = '{long}' WHERE id > 38"
        )),
        Step::Release,
        sql("DELETE FROM a WHERE id >= 0 AND id < 30"),
        sql(COMPACT),
        Step::Hold,
        transaction(vec![
            sql("DELETE FROM b"),
            insert("b", 20..36, 900),
            sql("UPDATE b SET id = 99, name = NULL WHERE id = 25"),
        ]),
    ]
}

/// The same with indexes, which are created before and after there are rows, and
/// built in several commits.
fn index_workload() -> Vec<Step> {
    let sql = |sql: &str| Step::Commit(vec![sql.to_string()]);
    let transaction = |statements: &[&str]| {
        let all = [&["BEGIN"], statements, &["COMMIT"]].concat();
        Step::Commit(all.into_iter().map(String::from).collect())
    };
    vec![
        sql("CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT)"),
        insert("a", 0..14, 700),
        sql("CREATE INDEX names ON a (name, id)"),
        transaction(&[
            "CREATE TABLE b (id INTEGER, name TEXT UNIQUE)",
            "INSERT INTO b VALUES (1, 'one'), (2, 'two'), (3, NULL), (4, NULL)",
            "UPDATE a SET id = -id WHERE id > 9",
        ]),
        Step::Reopen,
        sql("CREATE UNIQUE INDEX ids ON b (id)"),
        Step::Hold,
        transaction(&[
            "DROP INDEX names",
            "DELETE FROM a WHERE id > 2 AND id < 8",
            "UPDATE b SET id = 9 WHERE name = 'two'",
        ]),
        insert("a", 20..26, 900),
        sql("REINDEX TABLE a"),
        sql("CREATE UNIQUE INDEX names ON a (id, name)"),
        Step::Release,
        sql(COMPACT),
        sql("DROP INDEX ids"),
        sql("UPDATE a SET name = 'short'"),
        sql("REINDEX INDEX names"),
        sql("CREATE INDEX ids ON a (name)"),
    ]
}

/// With values that are moved out of their rows, and rows that are.
fn large_workload() -> Vec<Step> {
    let sql = |sql: &str| Step::Commit(vec![sql.to_string()]);
    let columns: Vec<_> = (0..150).map(|i| format!("c{i} INTEGER")).collect();
    let values = vec!["7"; 150].join(", ");
    vec![
        sql("CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT)"),
        sql(&format!(
            "INSERT INTO a VALUES (0, '{}'), (1, '{}')",
            Random::new(1).noise(9000),
            Random::new(2).noise(1500)
        )),
        Step::Commit(vec![
            "BEGIN".into(),
            format!(
                "CREATE TABLE b (id INTEGER, name TEXT, {})",
                columns.join(", ")
            ),
            format!(
                "INSERT INTO b VALUES (1, '{}', {values})",
                "z".repeat(3000) + &Random::new(3).noise(2000)
            ),
            "UPDATE a SET id = -id".into(),
            "COMMIT".into(),
        ]),
        Step::Reopen,
        Step::Hold,
        sql("UPDATE a SET name = name || '!' WHERE id < 0"),
        sql("UPDATE b SET id = 2, c9 = 1"),
        Step::Release,
        sql("DELETE FROM a"),
        sql(COMPACT),
        insert("a", 5..7, 3000),
        sql(
            "CREATE TABLE d (id INTEGER PRIMARY KEY, data BLOB, amount DECIMAL(30, 5), \
             size REAL, day DATE, time TIMESTAMP)",
        ),
        sql(&format!(
            "INSERT INTO d VALUES (1, {}, 1234.5, -2e-5, DATE '2027-01-01', NULL), \
             (2, X'00' || {}, -12345678901234567890.1, 0e0, NULL, TIMESTAMP '1900-01-01 12:00')",
            format_args!("CAST('{}' AS BLOB)", Random::new(4).noise(2500)),
            format_args!("CAST('{}' AS BLOB)", "abc".repeat(3000)),
        )),
        sql("UPDATE d SET id = 3, amount = -amount, data = data || X'FF' WHERE id = 1"),
    ]
}

/// Changes definitions, together with rows and by themselves.
fn definition_workload() -> Vec<Step> {
    let sql = |sql: &str| Step::Commit(vec![sql.to_string()]);
    let transaction = |statements: &[&str]| {
        let all = [&["BEGIN"], statements, &["COMMIT"]].concat();
        Step::Commit(all.into_iter().map(String::from).collect())
    };
    let large = Random::new(5).noise(6000);
    let names: Vec<_> = (0..14)
        .map(|i| format!("('{i}{}')", "n".repeat(700)))
        .collect();
    vec![
        sql("CREATE TABLE a (id INTEGER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, name TEXT)"),
        sql(&format!("INSERT INTO a (name) VALUES {}", names.join(", "))),
        sql("CREATE INDEX names ON a (name)"),
        transaction(&[
            "ALTER TABLE a RENAME TO b",
            "CREATE TABLE a (id INTEGER UNIQUE, \"some data\" TEXT DEFAULT 'none')",
            &format!("INSERT INTO a VALUES (1, '{large}'), (2, DEFAULT)"),
            "ALTER INDEX names RENAME TO titles",
        ]),
        Step::Reopen,
        sql("ALTER TABLE b ADD size INTEGER DEFAULT 7 NOT NULL CHECK (size > 0)"),
        sql("INSERT INTO b (name) VALUES ('new')"),
        Step::Hold,
        sql("UPDATE b SET size = id, name = 'short' WHERE id > 3"),
        transaction(&[
            "DROP INDEX titles",
            "ALTER TABLE b DROP name",
            "INSERT INTO b DEFAULT VALUES",
            "UPDATE b SET id = DEFAULT WHERE id < 3",
            "CREATE TABLE d (id INTEGER, name TEXT, b INTEGER REFERENCES b)",
            "CREATE TABLE gone (id INTEGER PRIMARY KEY)",
            "DROP TABLE gone",
            "CREATE VIEW v AS SELECT d.name, size FROM d JOIN b ON d.b = b.id",
            "CREATE VIEW all_v AS SELECT * FROM v",
        ]),
        sql(&format!(
            "INSERT INTO d SELECT 1, '{large}', MAX(id) FROM b"
        )),
        sql("DROP TABLE a"),
        Step::Release,
        sql(COMPACT),
        transaction(&[
            "ALTER TABLE b RENAME TO a",
            "ALTER TABLE a RENAME size TO number",
            "CREATE TABLE b (id INTEGER GENERATED ALWAYS AS IDENTITY, n INTEGER, CHECK (n < 99))",
            "INSERT INTO b (n) SELECT number FROM a",
        ]),
        sql("INSERT INTO b (n) VALUES (0)"),
        sql("CREATE INDEX names ON b (n, id)"),
        sql("DROP VIEW all_v"),
        transaction(&[
            "DROP VIEW v",
            "DROP TABLE d",
            "DROP TABLE a",
            "ALTER TABLE b RENAME TO a",
            "CREATE VIEW v AS SELECT n FROM a",
        ]),
        sql("INSERT INTO a (n) VALUES (1)"),
    ]
}

/// With rules that change rows of other tables, and that come and go. In one statement,
/// it is about rows in many pages.
fn rule_workload() -> Vec<Step> {
    let sql = |sql: &str| Step::Commit(vec![sql.to_string()]);
    let text = "t".repeat(600);
    let rows: Vec<_> = (0..24)
        .map(|i| format!("({i}, {}, '{text}')", i % 4))
        .collect();
    vec![
        sql("CREATE TABLE a (id INTEGER PRIMARY KEY, n INTEGER DEFAULT 1 CHECK (n > 0))"),
        sql("INSERT INTO a (id) VALUES (0), (1), (2), (3), (4)"),
        sql("CREATE TABLE b (id INTEGER PRIMARY KEY, \
             a INTEGER DEFAULT 4 REFERENCES a ON DELETE CASCADE ON UPDATE CASCADE, text TEXT)"),
        sql(&format!("INSERT INTO b VALUES {}", rows.join(", "))),
        sql("CREATE INDEX of_a ON b (a)"),
        sql("CREATE TABLE d (b INTEGER REFERENCES b ON DELETE SET NULL, id INTEGER)"),
        sql("INSERT INTO d SELECT id, id FROM b WHERE id % 3 = 0"),
        Step::Hold,
        sql("UPDATE a SET id = id + 10 WHERE id < 2"),
        sql("DELETE FROM a WHERE id = 11"),
        Step::Commit(
            [
                "BEGIN",
                "DELETE FROM d WHERE b IS NULL",
                "ALTER TABLE b DROP CONSTRAINT b_a_fkey",
                "ALTER TABLE b ADD CONSTRAINT other FOREIGN KEY (a) REFERENCES a \
                 ON DELETE SET DEFAULT",
                "ALTER TABLE a ADD CONSTRAINT few CHECK (n < 10)",
                "INSERT INTO a VALUES (2, 7), (5, 5) ON CONFLICT (id) DO UPDATE SET n = a.n + 8",
                "COMMIT",
            ]
            .map(String::from)
            .to_vec(),
        ),
        Step::Release,
        sql("DELETE FROM a WHERE id = 2"),
        Step::Reopen,
        sql(
            "CREATE VIEW v AS SELECT a.id, count(*) AS n FROM a JOIN b ON b.a = a.id GROUP BY a.id",
        ),
        sql("DELETE FROM b WHERE a = 4"),
        sql("INSERT INTO a VALUES (3, 3), (6, 3) ON CONFLICT DO NOTHING"),
    ]
}

fn open(disk: &SimDisk) -> Result<Database> {
    let mut db = Database::open_on(Box::new(disk.clone()))?;
    db.build_rows = 5;
    db.pager.set_checkpoint_size(CHECKPOINT_SIZE);
    Ok(db)
}

/// Opens or closes the session that has a snapshot.
fn hold(holder: &mut Option<Database>, disk: &SimDisk, step: &Step) -> Result<()> {
    *holder = None;
    if matches!(step, Step::Hold) {
        let mut db = open(disk)?;
        db.execute("BEGIN")?;
        *holder = Some(db);
    }
    Ok(())
}

/// Whether a log has more in it than zeros.
fn in_use(disk: &SimDisk, log: FileId) -> bool {
    disk.content(log).iter().any(|&byte| byte != 0)
}

fn commit(db: &mut Database, statements: &[String]) -> Result<()> {
    for sql in statements {
        let result = match &sql[..] {
            COMPACT => db.compact(),
            sql => db.execute(sql).map(|_| ()),
        };
        if let Err(e) = result {
            if db.in_transaction() {
                let _ = db.execute("ROLLBACK");
            }
            return Err(e);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
struct Contents {
    /// The ids in `a`, `b` and `d`, or `None` for a table that doesn't exist.
    tables: [Option<Vec<i64>>; 3],
    /// The values of all foreign keys.
    references: Vec<String>,
    /// The names of the indexes that statements can use.
    indexes: Vec<String>,
    /// The SQL of all tables but `c`, which the tests add.
    definitions: Vec<String>,
}

/// Tries again after a disk error. Tests that cause one only do that once.
fn execute_twice(db: &mut Database, sql: &str) -> Result<QueryResult> {
    match db.execute(sql) {
        Err(Error::Io(_)) => db.execute(sql),
        result => result,
    }
}

/// Reading all of it checks the structure and checksums of the pages, and that
/// the indexes agree with their tables.
fn contents(db: &mut Database) -> Contents {
    // Taking a lock can fail too.
    let mut select = |table| {
        let sql = format!("SELECT id FROM {table}");
        execute_twice(db, &sql)
    };
    let mut read = |table| match select(table) {
        Ok(QueryResult::Rows { rows, .. }) => Some(
            rows.iter()
                .map(|row| match row[..] {
                    [Value::Integer(id)] => id,
                    _ => panic!("{row:?}"),
                })
                .collect(),
        ),
        Err(Error::Semantic(_)) => None,
        other => panic!("table {table}: {other:?}"),
    };
    let tables = ["a", "b", "d"].map(&mut read);
    let keys = db.catalog.tables().flat_map(|table| {
        let keys = table.foreign_keys.iter();
        keys.map(|key| {
            let columns = key.columns.iter().map(|&place| &table.columns[place].name);
            let columns: Vec<_> = columns.map(|name| &name[..]).collect();
            format!("SELECT id, {} FROM {}", columns.join(", "), table.name)
        })
    });
    let mut keys: Vec<_> = keys.collect();
    keys.sort();
    let references = keys
        .iter()
        .map(|sql| format!("{:?}", execute_twice(db, sql).unwrap()));
    let references = references.collect();
    match try_check_indexes(db) {
        Err(Error::Io(_)) => try_check_indexes(db),
        result => result,
    }
    .unwrap();
    let unfinished = db.catalog.unfinished_indexes();
    let indexes = db.catalog.tables().flat_map(|table| &table.indexes);
    let names = indexes.filter_map(|index| index.name.clone());
    let mut indexes: Vec<_> = names.filter(|name| !unfinished.contains(name)).collect();
    indexes.sort();
    let tables_but_c = db.catalog.tables().filter(|table| table.name != "c");
    let mut definitions: Vec<_> = tables_but_c.map(|table| table.sql(&db.catalog)).collect();
    let views = db.catalog.views().into_iter();
    definitions.extend(views.map(|view| view.sql(&db.catalog)));
    definitions.sort();
    Contents {
        tables,
        references,
        indexes,
        definitions,
    }
}

/// The contents before the first commit of the workload and after each, and
/// the number of disk operations that it takes to run it all.
fn expected(workload: &[Step]) -> (Vec<Contents>, u64) {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    let mut states = vec![contents(&mut db)];
    let mut holder = None;
    for step in workload {
        match step {
            Step::Commit(statements) => {
                commit(&mut db, statements).unwrap();
                states.push(contents(&mut db));
            }
            Step::Reopen => {
                drop(db);
                db = open(&disk).unwrap();
            }
            Step::Hold | Step::Release => hold(&mut holder, &disk, step).unwrap(),
        }
    }
    drop(holder);
    db.close().unwrap();
    assert!(!disk.has_folder());
    assert!(!LOGS.iter().any(|&log| disk.exists(log)));
    // Reading the contents takes operations too, which `run` doesn't do.
    let disk = SimDisk::new();
    assert_eq!(run(&disk, workload), states.len() - 1);
    (states, disk.operations())
}

/// Calls `check` with each operation, on a few threads.
fn for_each_operation(operations: u64, check: impl Fn(u64) + Sync) {
    const THREADS: u64 = 4;
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let check = &check;
            scope.spawn(move || {
                (thread..operations)
                    .step_by(THREADS as usize)
                    .for_each(check)
            });
        }
    });
}

/// Runs the workload until something fails. Returns how many commits
/// succeeded.
fn run(disk: &SimDisk, workload: &[Step]) -> usize {
    let mut commits = 0;
    let Ok(mut db) = open(disk) else {
        return commits;
    };
    let mut holder = None;
    for step in workload {
        match step {
            Step::Commit(statements) => {
                if commit(&mut db, statements).is_err() {
                    return commits;
                }
                commits += 1;
            }
            Step::Reopen => {
                drop(db);
                db = match open(disk) {
                    Ok(db) => db,
                    Err(_) => return commits,
                }
            }
            Step::Hold | Step::Release => {
                if hold(&mut holder, disk, step).is_err() {
                    return commits;
                }
            }
        }
    }
    drop(holder);
    commits
}

/// Opens the database after a crash that followed `commits` commits, and
/// checks that they are there. The next one may be too, if it is complete.
fn check_recovery(disk: &SimDisk, states: &[Contents], commits: usize, case: &str) -> Database {
    let mut db = open(disk).unwrap_or_else(|e| panic!("{case}: {e}"));
    let found = contents(&mut db);
    let unfinished = db.catalog.unfinished_indexes();
    assert!(unfinished.is_empty(), "{case}: {unfinished:?}");
    let last = (commits + 1).min(states.len() - 1);
    assert!(
        states[commits..=last].contains(&found),
        "{case}: found {found:?} after {commits} commits"
    );
    db
}

/// Checks that a recovered database can be changed, and that this survives.
fn check_usable(mut db: Database, disk: &SimDisk, case: &str) {
    db.execute("CREATE TABLE c (id INTEGER)").unwrap();
    db.execute("INSERT INTO c VALUES (1)").unwrap();
    let before = contents(&mut db);
    // The power fails without the database having been closed.
    let disk = disk.restart(Survival::None);
    let mut db = open(&disk).unwrap_or_else(|e| panic!("{case}: {e}"));
    assert_eq!(contents(&mut db), before, "{case}");
    let rows = db.execute("SELECT id FROM c");
    assert!(
        matches!(&rows, Ok(QueryResult::Rows { rows, .. }) if rows.len() == 1),
        "{case}: {rows:?}"
    );
}

#[test]
fn committed_data_survives_a_crash_at_any_moment() {
    check_crashes(&workload());
}

#[test]
fn indexes_survive_a_crash_at_any_moment() {
    check_crashes(&index_workload());
}

#[test]
fn large_values_survive_a_crash_at_any_moment() {
    check_crashes(&large_workload());
}

#[test]
fn definitions_survive_a_crash_at_any_moment() {
    check_crashes(&definition_workload());
}

#[test]
fn rows_changed_by_rules_survive_a_crash_at_any_moment() {
    check_crashes(&rule_workload());
}

fn check_crashes(workload: &[Step]) {
    let (states, operations) = expected(workload);
    let with_both_logs = AtomicU32::new(0);
    for_each_operation(operations, |operation| {
        let mut random = Random::new(operation);
        let disk = SimDisk::new();
        disk.set_fault(operation, Fault::Crash);
        let commits = run(&disk, workload);
        assert!(disk.crashed(), "operation {operation}");
        let both = LOGS.iter().all(|&log| in_use(&disk, log));
        with_both_logs.fetch_add(both.into(), Ordering::Relaxed);

        let mut survivals = vec![Survival::None, Survival::All];
        for _ in 0..4 {
            survivals.push(Survival::Sectors(random.below(u64::MAX)));
            survivals.push(Survival::Writes(random.below(u64::MAX)));
        }
        for survival in survivals {
            let case = format!("operation {operation}, {survival:?}");
            let restarted = disk.restart(survival);
            // Crash again during the recovery, at a random moment.
            let trial = disk.restart(survival);
            drop(check_recovery(&trial, &states, commits, &case));
            let second = random.below(trial.operations() + 1);
            let seed = random.below(u64::MAX);
            restarted.set_fault(second, Fault::Crash);
            drop(open(&restarted));
            let restarted = restarted.restart(Survival::Writes(seed));
            let case = format!("{case}, then operation {second}, seed {seed}");
            let db = check_recovery(&restarted, &states, commits, &case);
            check_usable(db, &restarted, &case);
        }

        // Only the program is killed. The power fails during the recovery or
        // the commit after it, or later.
        for _ in 0..8 {
            check_power_failure_after_kill(&disk, &states, commits, &mut random);
        }
        let case = format!("operation {operation}, killed");
        disk.revive();
        let db = check_recovery(&disk, &states, commits, &case);
        check_usable(db, &disk, &case);
    });
    let with_both_logs = with_both_logs.into_inner();
    assert!(with_both_logs > 30, "{with_both_logs}");
}

/// Recovers from a killed program, whose unsynced writes the system still has,
/// and makes the power fail at a random moment while doing that.
fn check_power_failure_after_kill(
    disk: &SimDisk,
    states: &[Contents],
    commits: usize,
    random: &mut Random,
) {
    let resume = |disk: &SimDisk| {
        if let Ok(mut db) = open(disk) {
            let _ = db.execute("CREATE TABLE c (id INTEGER, name TEXT)");
        }
    };
    let trial = disk.fork();
    trial.revive();
    resume(&trial);
    let operation = random.below(trial.operations());
    let seed = random.below(u64::MAX);

    let disk = disk.fork();
    disk.revive();
    disk.set_fault(operation, Fault::Crash);
    resume(&disk);
    let case = format!("killed after {commits}, operation {operation}, seed {seed}");
    let disk = disk.restart(Survival::Writes(seed));
    drop(check_recovery(&disk, states, commits, &case));
}

/// The log's last commit may fill it exactly, so that there is nothing to
/// trim when it is opened.
#[test]
fn a_commit_that_was_not_synced_is_not_trusted() {
    let mut random = Random::new(11);
    let Step::Commit(large) = insert("a", 100..116, 900) else {
        unreachable!()
    };
    // A log with small commits to one table. The large one then changes pages
    // of another table, which nothing else in the log can restore.
    let prepare = |small| {
        let disk = SimDisk::new();
        let mut db = open(&disk).unwrap();
        for step in [
            "CREATE TABLE a (id INTEGER NOT NULL, name TEXT)",
            "CREATE TABLE b (id INTEGER NOT NULL, name TEXT)",
        ] {
            db.execute(step).unwrap();
        }
        let Step::Commit(rows) = insert("a", 0..14, 900) else {
            unreachable!()
        };
        commit(&mut db, &rows).unwrap();
        drop(db);
        let mut db = open(&disk).unwrap();
        // So that the lengths of the commits add up to that of the file.
        db.pager.write_whole_pages();
        for id in 0..small {
            db.execute(&format!("INSERT INTO b VALUES ({id}, 'x')"))
                .unwrap();
        }
        (disk, db)
    };
    let mut exact = 0;
    for small in 0..9 {
        let (_, mut db) = prepare(small);
        let before = contents(&mut db);
        commit(&mut db, &large).unwrap();
        let states = [before, contents(&mut db)];
        for operation in 0.. {
            let (disk, mut db) = prepare(small);
            disk.set_fault(disk.operations() + operation, Fault::Crash);
            let committed = commit(&mut db, &large).is_ok();
            drop(db);
            if committed {
                break;
            }
            let log = disk.content(FileId::Log);
            if log.last().is_some_and(|&byte| byte != 0) {
                exact += 1;
                for _ in 0..200 {
                    check_power_failure_after_kill(&disk, &states, 0, &mut random);
                }
            }
        }
    }
    assert!(exact > 0);
}

#[test]
fn a_new_database_survives_at_once() {
    let disk = SimDisk::new();
    let db = open(&disk).unwrap();
    let main = disk.restart(Survival::None).content(FileId::Main);
    assert_eq!(main.len(), 2 * PAGE_SIZE);
    assert!(main.starts_with(b"TRADEWND"));
    drop(db);
}

/// The pages of an unfinished commit must not get mixed up with those of the
/// next one, which takes its place in the log.
#[test]
fn an_unfinished_commit_does_not_mix_with_the_next() {
    let statement = |ids| match insert("a", ids, 900) {
        Step::Commit(statements) => statements,
        _ => unreachable!(),
    };
    let (unfinished, next) = (statement(100..112), statement(200..212));
    let mut random = Random::new(9);

    // The first commit fails either because of an error, after which the
    // program goes on, or because the program is killed. In the second case,
    // an error then keeps the next open from emptying the log.
    for killed in [false, true] {
        // The commit writes its four pages two at a time.
        for failure in 4..6 {
            for crash in 0.. {
                let (disk, states) = disk_with_log();
                let mut db = open(&disk).unwrap();
                db.execute("INSERT INTO a VALUES (50, 'x')").unwrap();
                let before = contents(&mut db);
                assert_eq!(before.tables[0].as_ref().unwrap().len(), states.len());
                let fault = if killed { Fault::Crash } else { Fault::Error };
                disk.set_fault(disk.operations() + failure, fault);
                assert!(commit(&mut db, &unfinished).is_err());
                if killed {
                    drop(db);
                    disk.revive();
                    // Open the lock folder and take three locks (0 to 3). Write
                    // the first log again and sync it (4 and 5). Trim the
                    // second, write it again and sync it (6 to 8). Write the
                    // state and release a lock (9 to 11). For the checkpoint,
                    // take two locks and release one (12 to 14), copy the
                    // first log to the main file (15 and 16), and sync that.
                    disk.set_fault(17, Fault::Error);
                    db = open(&disk).unwrap();
                    assert!(disk.content(FileId::Log2).len() > PAGE_SIZE);
                }
                assert_eq!(contents(&mut db), before);

                disk.set_fault(disk.operations() + crash, Fault::Crash);
                let committed = commit(&mut db, &next).is_ok();
                let after = committed.then(|| {
                    let mut after = before.clone();
                    after.tables[0].as_mut().unwrap().extend(200..212);
                    after
                });
                drop(db);
                for _ in 0..60 {
                    let survival = Survival::Writes(random.below(u64::MAX));
                    let case = format!("{killed}, {failure}, {crash}, {survival:?}");
                    let mut db =
                        open(&disk.restart(survival)).unwrap_or_else(|e| panic!("{case}: {e}"));
                    let found = contents(&mut db);
                    match &after {
                        Some(after) => assert_eq!(found, *after, "{case}"),
                        None => {
                            let ids = found.tables[0].as_ref().unwrap();
                            let new = ids.iter().filter(|&&id| id >= 200).count();
                            assert!(new == 0 || new == 12, "{case}: {ids:?}");
                            assert!(!ids.contains(&100), "{case}: {ids:?}");
                        }
                    }
                }
                if committed {
                    break;
                }
            }
        }
    }
}

#[test]
fn a_disk_error_at_any_moment_loses_nothing() {
    check_disk_errors(&workload());
}

#[test]
fn a_disk_error_at_any_moment_keeps_indexes_right() {
    check_disk_errors(&index_workload());
}

#[test]
fn a_disk_error_at_any_moment_keeps_large_values_right() {
    check_disk_errors(&large_workload());
}

#[test]
fn a_disk_error_at_any_moment_keeps_definitions_right() {
    check_disk_errors(&definition_workload());
}

#[test]
fn a_disk_error_at_any_moment_keeps_rows_changed_by_rules_right() {
    check_disk_errors(&rule_workload());
}

fn check_disk_errors(workload: &[Step]) {
    let (states, operations) = expected(workload);
    let still_usable = AtomicU32::new(0);
    for_each_operation(operations, |operation| {
        let mut random = Random::new(operation);
        let disk = SimDisk::new();
        disk.set_fault(operation, Fault::Error);
        let mut db = open(&disk).or_else(|_| open(&disk)).unwrap();
        let mut commits = 0;
        let mut holder = None;
        for step in workload {
            let case = format!("operation {operation}, commit {commits}");
            let Step::Commit(statements) = step else {
                if !matches!(step, Step::Reopen) {
                    // The one error may have been in opening it.
                    hold(&mut holder, &disk, step)
                        .or_else(|_| hold(&mut holder, &disk, step))
                        .unwrap();
                    continue;
                }
                drop(db);
                // The one error may have been in opening it.
                db = open(&disk).or_else(|_| open(&disk)).unwrap();
                continue;
            };
            if commit(&mut db, statements).is_err() {
                if db.pager.check_usable().is_ok() {
                    still_usable.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(contents(&mut db), states[commits], "{case}");
                } else {
                    drop(db);
                    // Everybody has to close the database.
                    holder = None;
                    for _ in 0..8 {
                        check_power_failure_after_kill(&disk, &states, commits, &mut random);
                    }
                    db = check_recovery(&disk, &states, commits, &case);
                }
                // It may have been committed in spite of the error.
                if contents(&mut db) == states[commits] {
                    commit(&mut db, statements).unwrap_or_else(|e| panic!("{case}: {e}"));
                }
            }
            commits += 1;
            if db.pager.check_usable().is_err() {
                // The commit worked, but emptying the log after it didn't.
                drop(db);
                holder = None;
                db = open(&disk).unwrap();
            }
            assert_eq!(contents(&mut db), states[commits], "{case}");
        }
        drop(holder);
        drop(db);
        let mut db = open(&disk).or_else(|_| open(&disk)).unwrap();
        assert_eq!(contents(&mut db), states[commits]);
    });
    let still_usable = still_usable.into_inner();
    assert!(still_usable > 20, "{still_usable}");
}

/// A disk with a log of three commits, left behind by a killed program, and
/// the contents before the first and after each.
fn disk_with_log() -> (SimDisk, Vec<Contents>) {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE a (id INTEGER NOT NULL, name TEXT)")
        .unwrap();
    drop(db);
    let mut db = open(&disk).unwrap();
    let mut states = vec![contents(&mut db)];
    for id in 0..3 {
        db.execute(&format!("INSERT INTO a VALUES ({id}, 'x')"))
            .unwrap();
        states.push(contents(&mut db));
    }
    disk.set_fault(disk.operations(), Fault::Crash);
    drop(db);
    disk.revive();
    (disk, states)
}

/// After a power failure, the state file may be older than the logs. An error
/// before the logs have been read must not make anything rely on it.
#[test]
fn an_error_while_opening_does_not_lose_commits() {
    for operation in 0..12 {
        let disk = SimDisk::new();
        let mut db = open(&disk).unwrap();
        db.execute("CREATE TABLE a (id INTEGER NOT NULL, name TEXT)")
            .unwrap();
        db.execute("INSERT INTO a VALUES (1, 'x')").unwrap();
        let mut file: Box<dyn Disk> = Box::new(disk.clone());
        file.open_folder().unwrap();
        let mut old = vec![0; file.length(FileId::State).unwrap() as usize];
        file.read(FileId::State, 0, &mut old).unwrap();
        db.execute("INSERT INTO a VALUES (2, 'x')").unwrap();
        let expected = contents(&mut db);
        disk.set_fault(disk.operations(), Fault::Crash);
        drop(db);
        disk.revive();
        file.write(FileId::State, 0, &old).unwrap();

        disk.set_fault(disk.operations() + operation, Fault::Error);
        drop(open(&disk));
        let found = contents(&mut open(&disk).or_else(|_| open(&disk)).unwrap());
        assert_eq!(found, expected, "operation {operation}");
    }
}

#[test]
fn damage_to_the_log_is_noticed() {
    let (disk, states) = disk_with_log();
    let log = disk.content(FileId::Log);
    // Each commit changes one page, and writes what it changed in it. Zeros follow the
    // last.
    let ends = frame_ends(&log);
    let &[_, second, end] = &ends[..] else {
        panic!("{ends:?}")
    };
    assert!(end < 500);
    assert!(log.len() > end && log[end..].iter().all(|&byte| byte == 0));
    for at in (0..log.len()).step_by(7).chain(0..100) {
        let disk = SimDisk::with_content(disk.content(FileId::Main), log.clone(), Vec::new());
        disk.damage(FileId::Log, at, log[at] ^ 0x40);
        let result = open(&disk);
        if at < second {
            assert!(matches!(result, Err(Error::Corrupt(_))), "byte {at}");
        } else {
            // This looks the same as a commit that was never finished.
            let found = contents(&mut result.unwrap());
            let expected = if at < end { &states[2] } else { &states[3] };
            assert_eq!(found, *expected, "byte {at}");
        }
    }
}

#[test]
fn a_log_from_another_database_is_refused() {
    let (disk, _) = disk_with_log();
    let log = disk.content(FileId::Log);
    let (other, _) = disk_with_log();
    for main in [Vec::new(), other.content(FileId::Main)] {
        let disk = SimDisk::with_content(main.clone(), log.clone(), Vec::new());
        let error = open(&disk).err().unwrap().to_string();
        assert!(error.contains("simulated-log"), "{error}");
        assert_eq!(disk.content(FileId::Main), main);
        assert_eq!(disk.content(FileId::Log), log);
    }
}

/// Version 1 of the log only had whole pages, and frames that are the same as now.
#[test]
fn a_log_of_version_1_is_recovered() {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE a (id INTEGER NOT NULL, name TEXT)")
        .unwrap();
    drop(db);
    let mut db = open(&disk).unwrap();
    db.pager.write_whole_pages();
    for id in 0..3 {
        db.execute(&format!("INSERT INTO a VALUES ({id}, 'x')"))
            .unwrap();
    }
    let expected = contents(&mut db);
    disk.set_fault(disk.operations(), Fault::Crash);
    drop(db);
    disk.revive();

    let mut log = disk.content(FileId::Log);
    assert_eq!(
        frame_ends(&log),
        [1, 2, 3].map(|frames| 44 + frames * (36 + PAGE_SIZE))
    );
    assert_eq!(log[8..12], [3, 0, 0, 0]);
    log[8] = 1;
    let checksum = crc32c(&[&log[..40]]);
    log[40..44].copy_from_slice(&checksum.to_le_bytes());
    let disk = SimDisk::with_content(disk.content(FileId::Main), log, Vec::new());
    let mut db = open(&disk).unwrap();
    assert_eq!(contents(&mut db), expected);
    check_usable(db, &disk, "version 1");

    // Changes are not part of that version.
    let (disk, _) = disk_with_log();
    let mut log = disk.content(FileId::Log);
    log[8] = 1;
    let checksum = crc32c(&[&log[..40]]);
    log[40..44].copy_from_slice(&checksum.to_le_bytes());
    let disk = SimDisk::with_content(disk.content(FileId::Main), log, Vec::new());
    assert!(matches!(open(&disk), Err(Error::Corrupt(_))));
}

/// The next log has to start with every page that a log only has changes to, while
/// nobody can commit. So a log only has changes to a limited number of pages.
#[test]
fn a_log_has_only_changes_to_few_pages() {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE a (id INTEGER NOT NULL, name TEXT)")
        .unwrap();
    let Step::Commit(rows) = insert("a", 0..48, 900) else {
        unreachable!()
    };
    commit(&mut db, &rows).unwrap();
    drop(db);
    let mut db = open(&disk).unwrap();
    // That is 2 pages, and it may have only changes to four times as many.
    db.pager.set_checkpoint_size(8_200);
    // Four rows are in a page.
    for id in (0..40).step_by(4) {
        db.execute(&format!("UPDATE a SET id = id + 100 WHERE id = {id}"))
            .unwrap();
    }
    let expected = contents(&mut db);
    disk.set_fault(disk.operations(), Fault::Crash);
    drop(db);
    disk.revive();

    let log = disk.content(FileId::Log);
    let mut start = 44;
    // The pages that it has whole, and those that it only has changes to.
    let (mut whole, mut only_changes) = (Vec::new(), Vec::new());
    for end in frame_ends(&log) {
        let page = u32::from_le_bytes(*log[start..].first_chunk().unwrap());
        if log[start + 4] & 2 == 0 {
            whole.push(page);
        } else if !whole.contains(&page) && !only_changes.contains(&page) {
            only_changes.push(page);
        }
        start = end;
    }
    assert_eq!(only_changes.len(), 8, "{only_changes:?}");
    assert_eq!(whole.len(), 2, "{whole:?}");
    assert!(only_changes.iter().all(|page| !whole.contains(page)));
    // The log is full with that, and the next one starts with those 8 pages.
    let next = disk.content(FileId::Log2);
    let carried = frame_ends(&next).len();
    assert_eq!(carried, 8);
    assert!(next[44 + 4] & 4 != 0);
    assert_eq!(contents(&mut open(&disk).unwrap()), expected);
}

/// Rows that are deleted or changed together go through each page once, and the log
/// says which cells were taken out of a page, or which bytes changed, and doesn't have
/// the page.
#[test]
fn many_changed_rows_take_little_of_the_log() {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT)")
        .unwrap();
    let Step::Commit(rows) = insert("a", 0..600, 40) else {
        unreachable!()
    };
    commit(&mut db, &rows).unwrap();
    drop(db);
    let mut db = open(&disk).unwrap();
    db.pager.set_checkpoint_size(1 << 20);
    db.execute("DELETE FROM a WHERE id % 3 = 0").unwrap();
    // As long as the names that the rows have, and nearly the same.
    let name = "x".repeat(39) + "y";
    db.execute(&format!("UPDATE a SET name = '{name}' WHERE id % 3 = 1"))
        .unwrap();
    let expected = contents(&mut db);
    assert_eq!(expected.tables[0].as_ref().unwrap().len(), 400);
    disk.set_fault(disk.operations(), Fault::Crash);
    drop(db);
    disk.revive();

    let log = disk.content(FileId::Log);
    let ends = frame_ends(&log);
    // The table and its index have more than 10 pages, and those of the table are in
    // both commits.
    assert!(ends.len() > 15, "{}", ends.len());
    let mut start = 44;
    for &end in &ends {
        assert!(log[start + 4] & 2 != 0, "a whole page");
        assert!(end - start < 36 + 400, "{} bytes", end - start);
        start = end;
    }
    let mut db = open(&disk).unwrap();
    assert_eq!(contents(&mut db), expected);
    try_check_indexes(&mut db).unwrap();

    // One commit doesn't go beyond what the log may have only changes to, which is 4
    // pages when it is as small as this.
    db.pager.set_checkpoint_size(4_000);
    db.execute("DELETE FROM a WHERE id % 3 = 1").unwrap();
    let expected = contents(&mut db);
    disk.set_fault(disk.operations(), Fault::Crash);
    drop(db);
    disk.revive();
    let logs = LOGS.map(|log| disk.content(log));
    let log = logs.iter().find(|log| !log.is_empty()).unwrap();
    let mut start = 44;
    let mut only_changes = 0;
    for end in frame_ends(log) {
        only_changes += usize::from(log[start + 4] & 6 == 2);
        start = end;
    }
    assert_eq!(only_changes, 4);
    let mut db = open(&disk).unwrap();
    assert_eq!(contents(&mut db), expected);
    check_usable(db, &disk, "many rows");
}

/// If a change of logs fails after it has started the other log, that must not stay, or
/// the two logs wouldn't fit together after the next commit.
#[test]
fn a_failed_change_of_logs_leaves_nothing_behind() {
    let prepare = || {
        let disk = SimDisk::new();
        let mut db = open(&disk).unwrap();
        db.execute("CREATE TABLE a (id INTEGER NOT NULL, name TEXT)")
            .unwrap();
        drop(db);
        let mut db = open(&disk).unwrap();
        db.pager.set_checkpoint_size(150);
        // Both logs have been in use after this.
        for id in 0..8 {
            db.execute(&format!("INSERT INTO a VALUES ({id}, 'x')"))
                .unwrap();
        }
        (disk, db)
    };
    let (disk, mut db) = prepare();
    let before = disk.operations();
    for id in 8..12 {
        db.execute(&format!("INSERT INTO a VALUES ({id}, 'x')"))
            .unwrap();
    }
    let operations = disk.operations() - before;
    assert!(operations > 20);
    drop(db);

    // The power fails during the commits after the failure, which are in the log that was
    // to be left.
    let check = |fault: Fault, operation: u64, crash: u64| {
        let case = format!("{fault:?} at operation {operation}, crash {crash} later");
        let (disk, mut db) = prepare();
        let start = disk.operations() + operation;
        disk.set_fault(start, fault);
        disk.set_fault(start + 1 + crash, Fault::Crash);
        let mut safe = 8;
        for id in 8..14 {
            let result = db.execute(&format!("INSERT INTO a VALUES ({id}, 'x')"));
            if disk.crashed() {
                break;
            }
            // A change of logs that fails after the commit is not an error.
            if result.is_ok() {
                safe += 1;
            } else if db.pager.check_usable().is_err() {
                // Opening it again recovers the logs, which is another case.
                return false;
            }
        }
        if !disk.crashed() {
            return false;
        }
        drop(db);
        disk.revive();
        let mut db = open(&disk).unwrap_or_else(|e| panic!("{case}: {e}"));
        let found = contents(&mut db).tables[0].as_ref().map(Vec::len);
        assert!(found >= Some(safe), "{case}: {found:?}");
        check_usable(db, &disk, &case);
        true
    };
    let cases = AtomicU32::new(0);
    for_each_operation(operations, |operation| {
        for fault in [Fault::Error, Fault::Full] {
            for crash in 0..30 {
                if check(fault, operation, crash) {
                    cases.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    });
    assert!(cases.into_inner() > 100);
}

/// An old copy of the main file must not get pages from a newer log.
#[test]
fn a_log_does_not_apply_to_a_restored_backup() {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE a (id INTEGER NOT NULL, name TEXT)")
        .unwrap();
    drop(db);
    let backup = disk.content(FileId::Main);
    for (ids, last) in [(0..40, false), (40..42, true)] {
        let mut db = open(&disk).unwrap();
        let Step::Commit(rows) = insert("a", ids, 500) else {
            unreachable!()
        };
        commit(&mut db, &rows).unwrap();
        if last {
            disk.set_fault(disk.operations(), Fault::Crash);
        }
        drop(db);
    }
    let log = disk.content(FileId::Log);
    let restored = SimDisk::with_content(backup.clone(), log, Vec::new());
    let error = open(&restored).err().unwrap().to_string();
    assert!(error.contains("simulated-log"), "{error}");
    assert_eq!(restored.content(FileId::Main), backup);
    // Without the log, the backup is fine. With it, so is the original.
    let restored = SimDisk::with_content(backup, Vec::new(), Vec::new());
    assert_eq!(
        contents(&mut open(&restored).unwrap()).tables[0],
        Some(vec![])
    );
    disk.revive();
    let [rows, ..] = contents(&mut open(&disk).unwrap()).tables;
    assert_eq!(rows.unwrap().len(), 42);
}

/// Where the frames of a log end.
fn frame_ends(log: &[u8]) -> Vec<usize> {
    let mut ends = Vec::new();
    let mut start = 44;
    while log.len() >= start + 36 && log[start..start + 36].iter().any(|&byte| byte != 0) {
        let flags = u32::from_le_bytes(*log[start + 4..].first_chunk().unwrap());
        let length = match flags & 2 {
            0 => PAGE_SIZE,
            _ => (flags >> 8) as usize,
        };
        start += 36 + length;
        ends.push(start);
    }
    ends
}

/// A disk with both logs in use, left behind by a killed program, and the
/// contents before the first commit and after each. Two commits are in the
/// first log, and two in the second.
fn disk_with_both_logs() -> (SimDisk, Vec<Contents>) {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE a (id INTEGER NOT NULL, name TEXT)")
        .unwrap();
    drop(db);
    let mut db = open(&disk).unwrap();
    // A commit takes about 80 bytes for what it changed in a page.
    db.pager.set_checkpoint_size(150);
    let mut holder = None;
    hold(&mut holder, &disk, &Step::Hold).unwrap();
    let mut states = vec![contents(&mut db)];
    for id in 0..4 {
        db.execute(&format!("INSERT INTO a VALUES ({id}, 'x')"))
            .unwrap();
        states.push(contents(&mut db));
    }
    disk.set_fault(disk.operations(), Fault::Crash);
    drop((holder, db));
    disk.revive();
    assert!(LOGS.iter().all(|&log| in_use(&disk, log)));
    (disk, states)
}

#[test]
fn two_logs_are_recovered_in_order() {
    let (disk, states) = disk_with_both_logs();
    let [main, log, log2] =
        [FileId::Main, FileId::Log, FileId::Log2].map(|file| disk.content(file));
    // Which file has which log doesn't matter.
    for (log, log2) in [(&log, &log2), (&log2, &log)] {
        let disk = SimDisk::with_content(main.clone(), log.clone(), log2.clone());
        assert_eq!(contents(&mut open(&disk).unwrap()), states[4]);
    }
    // Without the first, the second has nothing to build on.
    let refused = |main: &Vec<u8>, log: &Vec<u8>, log2: &Vec<u8>| {
        let disk = SimDisk::with_content(main.clone(), log.clone(), log2.clone());
        let error = open(&disk).err().unwrap().to_string();
        assert!(error.contains("simulated-log"), "{error}");
        // Nothing has been touched.
        assert!(disk.content(FileId::Main) == *main);
        assert!(disk.content(FileId::Log) == *log);
        assert!(disk.content(FileId::Log2) == *log2);
    };
    refused(&main, &Vec::new(), &log2);
    // Nor do logs of separate databases fit together.
    let (other, _) = disk_with_both_logs();
    refused(&main, &log, &other.content(FileId::Log2));
    refused(&main, &other.content(FileId::Log), &log2);
    refused(&other.content(FileId::Main), &log, &log2);
}

/// The first log was complete before the second was started, so any damage to
/// it can be told from an unfinished commit.
#[test]
fn damage_to_either_log_is_noticed() {
    let (disk, states) = disk_with_both_logs();
    // The second log starts with the page that the first only has changes to.
    for (file, frames) in [(FileId::Log, 2), (FileId::Log2, 3)] {
        let content = disk.content(file);
        let ends = frame_ends(&content);
        assert_eq!(ends.len(), frames);
        // Whether a frame has changes, and whether it carries a page over.
        let flags: Vec<u8> = std::iter::once(44)
            .chain(ends.iter().copied())
            .take(frames)
            .map(|start| content[start + 4] & 6)
            .collect();
        match file {
            FileId::Log => assert_eq!(flags, [2, 2]),
            _ => assert_eq!(flags, [4, 2, 2]),
        }
        let certain = ends[1];
        let end = ends[frames - 1];
        for at in (0..end).step_by(11).chain(0..100).chain(end - 150..end) {
            let disk = disk.fork();
            disk.damage(file, at, content[at] ^ 0x40);
            let result = open(&disk);
            if at < certain {
                assert!(matches!(result, Err(Error::Corrupt(_))), "{file:?} {at}");
            } else {
                assert_eq!(contents(&mut result.unwrap()), states[3], "{file:?} {at}");
            }
        }
    }
}

/// Changes random bytes of a database file, and calls `use_it` with it. Checksums
/// catch accidental damage, so this makes them right again to get at the checks
/// behind them. Returns how many of the files were refused.
fn damage(good: &[u8], use_it: impl Fn(&mut Database) -> Result<QueryResult>) -> u32 {
    let pages = good.len() / PAGE_SIZE;
    let mut random = Random::new(5);
    let mut refused = 0;
    for _ in 0..2000 {
        let mut bad = good.to_vec();
        for _ in 0..=random.below(4) {
            let no = random.below(pages as u64) as usize;
            // Half of the damage is where a page's structure is.
            let range = if random.below(2) == 0 { 40 } else { PAGE_SIZE };
            let at = no * PAGE_SIZE + random.below(range as u64) as usize;
            bad[at] = random.below(256) as u8;
            let page = bad[no * PAGE_SIZE..].first_chunk_mut().unwrap();
            seal(no as u32, page);
        }
        let disk = SimDisk::with_content(bad, Vec::new(), Vec::new());
        let outcome = open(&disk).and_then(|mut db| {
            db.check()?;
            use_it(&mut db)
        });
        refused += u32::from(outcome.is_err());
    }
    refused
}

#[test]
fn damage_with_valid_checksums_never_panics() {
    let disk = SimDisk::new();
    assert_eq!(run(&disk, &workload()), 14);
    let refused = damage(&disk.content(FileId::Main), |db| {
        db.execute("SELECT * FROM a WHERE id = 5")?;
        db.execute("SELECT * FROM b")?;
        db.execute("INSERT INTO a VALUES (1, 'x')")?;
        db.execute("UPDATE a SET name = 'a longer name' WHERE id < 35")?;
        db.execute("DELETE FROM b")?;
        db.execute("CREATE TABLE d (a INTEGER)")
    });
    assert!(refused > 500, "{refused}");
}

/// With all types, and large values in all the ways that they are stored.
#[test]
fn damaged_large_values_with_valid_checksums_never_panic() {
    let disk = SimDisk::new();
    run(&disk, &large_workload());
    let refused = damage(&disk.content(FileId::Main), |db| {
        let results = [
            "SELECT * FROM a",
            "SELECT * FROM b",
            "SELECT * FROM d ORDER BY amount, day, time",
            "SELECT LENGTH(data), EXTRACT(YEAR FROM day), amount * size FROM d WHERE id = 1",
            "UPDATE b SET c5 = 1",
            "UPDATE a SET name = name || 'x' WHERE id = 5",
            "CREATE INDEX days ON d (day, time, amount, size)",
            "DELETE FROM b",
            "DELETE FROM d",
            "INSERT INTO a SELECT id + 10, name FROM a",
        ]
        .map(|sql| db.execute(sql));
        let mut errors = results.into_iter().filter(Result::is_err);
        errors.next().unwrap_or(Ok(QueryResult::TableCreated))
    });
    assert!(refused > 500, "{refused}");
}

/// With defaults, numbers that are assigned automatically, and columns that were
/// added and dropped.
#[test]
fn damaged_definitions_with_valid_checksums_never_panic() {
    let disk = SimDisk::new();
    let mut workload = definition_workload();
    // Before most of it is dropped.
    workload.truncate(workload.len() - 2);
    run(&disk, &workload);
    let refused = damage(&disk.content(FileId::Main), |db| {
        let results = [
            "SELECT * FROM a",
            "INSERT INTO a (number) VALUES (5), (DEFAULT)",
            "INSERT INTO b (n) VALUES (5)",
            "UPDATE a SET id = DEFAULT, number = DEFAULT WHERE id > 5",
            "ALTER TABLE a ADD name TEXT DEFAULT 'x'",
            "ALTER TABLE b RENAME n TO m",
            "ALTER INDEX names RENAME TO others",
            "ALTER TABLE a DROP number",
            "SELECT * FROM a",
            "DROP TABLE b",
            "DROP TABLE a",
            "DROP TABLE d",
        ]
        .map(|sql| db.execute(sql));
        let mut errors = results.into_iter().filter(Result::is_err);
        errors.next().unwrap_or(Ok(QueryResult::TableCreated))
    });
    assert!(refused > 500, "{refused}");
}

/// One of the indexes is unfinished, so opening the file removes it.
#[test]
fn damaged_indexes_with_valid_checksums_never_panic() {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, name TEXT)")
        .unwrap();
    let Step::Commit(rows) = insert("a", 0..30, 400) else {
        unreachable!()
    };
    commit(&mut db, &rows).unwrap();
    db.execute("CREATE INDEX names ON a (name, id)").unwrap();
    begin_build(&mut db, "CREATE INDEX left ON a (name, id)");
    db.build_rows = 20;
    assert!(!db.build_step("left").unwrap());
    db.close().unwrap();
    let good = disk.content(FileId::Main);

    let name = "x".repeat(400);
    let refused = damage(&good, |db| {
        // Each of these may fail without keeping the others from being tried.
        let results = [
            "SELECT * FROM a WHERE id = 5",
            &format!("SELECT * FROM a WHERE name = '{name}' AND id > 20"),
            "INSERT INTO a VALUES (50, 'new')",
            "UPDATE a SET id = -id WHERE id > 3 AND id < 9",
            "DELETE FROM a WHERE id > 10 AND id < 25",
            "CREATE UNIQUE INDEX ids ON a (id, name)",
            "DROP INDEX names",
            "DROP INDEX ids",
        ]
        .map(|sql| db.execute(sql));
        results.into_iter().next_back().unwrap()
    });
    assert!(refused > 100, "{refused}");
}

/// A transaction with a change, and queries that need a temporary file. Returns
/// the results.
fn query_with_little_memory(db: &mut Database) -> Result<Vec<QueryResult>> {
    db.pager.set_memory(1);
    db.execute("BEGIN")?;
    db.execute("INSERT INTO t VALUES (100, 'later')")?;
    let results = [
        "SELECT a % 7, b FROM t ORDER BY b DESC, a",
        "SELECT b, COUNT(DISTINCT a % 3), MAX(a) FROM t GROUP BY b ORDER BY b",
        "SELECT DISTINCT a % 20 AS n FROM t ORDER BY n LIMIT 5",
    ]
    .map(|sql| db.execute(sql));
    let results = results.into_iter().collect::<Result<_>>()?;
    db.execute("COMMIT")?;
    Ok(results)
}

/// Makes something go wrong at each operation of queries with a temporary file.
/// Another session has the database open all the time, and the one that opens it
/// next cleans up.
#[test]
fn queries_survive_anything_that_goes_wrong_with_temporary_files() {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT)")
        .unwrap();
    let rows: Vec<_> = (0..25)
        .map(|i| format!("({i}, 'text {}')", i * 5 % 8))
        .collect();
    db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
        .unwrap();
    db.close().unwrap();
    let start = |disk: &SimDisk| {
        let other = open(disk).unwrap();
        (
            other,
            Database::open_on(Box::new(disk.program(None))).unwrap(),
        )
    };
    let count = |db: &mut Database| match db.execute("SELECT COUNT(*) FROM t").unwrap() {
        QueryResult::Rows { rows, .. } => match rows[0][0] {
            Value::Integer(count) => count,
            _ => unreachable!(),
        },
        other => panic!("{other:?}"),
    };

    let whole = disk.fork();
    let (other, mut db) = start(&whole);
    let first = whole.operations();
    let expected = query_with_little_memory(&mut db).unwrap();
    let operations = whole.operations() - first;
    assert!(
        whole.temporary_blocks() > 200,
        "{}",
        whole.temporary_blocks()
    );
    drop((db, other));

    let (left_behind, failed) = (AtomicU32::new(0), AtomicU32::new(0));
    for_each_operation(operations * 4, |number| {
        let fault = [Fault::Error, Fault::Full, Fault::Kill, Fault::Crash][(number % 4) as usize];
        let case = format!("operation {}: {fault:?}", number / 4);
        let disk = disk.fork();
        let (mut other, mut db) = start(&disk);
        disk.set_fault(disk.operations() + number / 4, fault);
        let result = query_with_little_memory(&mut db);
        failed.fetch_add(u32::from(result.is_err()), Ordering::Relaxed);
        match fault {
            Fault::Crash => {
                drop((db, other));
                for survival in [Survival::None, Survival::All, Survival::Sectors(number)] {
                    let disk = disk.restart(survival);
                    let mut db = open(&disk).unwrap();
                    assert!(disk.sessions_with_temporary_files().is_empty(), "{case}");
                    assert!([25, 26].contains(&count(&mut db)), "{case}");
                }
                return;
            }
            Fault::Kill => {
                let files = disk.sessions_with_temporary_files().len();
                left_behind.fetch_add(files as u32, Ordering::Relaxed);
                drop(db);
                db = Database::open_on(Box::new(disk.program(None))).unwrap();
                assert!(disk.sessions_with_temporary_files().is_empty(), "{case}");
            }
            Fault::Error | Fault::Full => {
                if let Ok(results) = &result {
                    assert_eq!(*results, expected, "{case}");
                }
                // The session goes on, unless it was the commit that failed.
                if db.pager.check_usable().is_err() {
                    drop((db, other));
                    other = open(&disk).unwrap();
                    db = open(&disk).unwrap();
                } else if db.in_transaction() {
                    db.execute("ROLLBACK").unwrap();
                }
            }
        }
        // Everything works as before. The change may be there, but snapshots
        // only have it once it has been synced, which the next commit does.
        db.execute("INSERT INTO t VALUES (101, NULL)").unwrap();
        db.execute("DELETE FROM t WHERE a >= 100").unwrap();
        assert_eq!(count(&mut other), 25, "{case}");
        assert_eq!(
            query_with_little_memory(&mut db).unwrap(),
            expected,
            "{case}"
        );
        assert!(disk.sessions_with_temporary_files().is_empty(), "{case}");
        drop((db, other));
        assert!(!disk.has_folder(), "{case}");
    });
    let (left_behind, failed) = (left_behind.into_inner(), failed.into_inner());
    assert!(
        left_behind > 200 && u64::from(failed) > operations * 3,
        "{left_behind}, {failed} of {operations}"
    );
}

/// Interrupts each statement of a workload at any check, until it is done before
/// that.
#[test]
fn interrupted_statements_change_nothing() {
    let (mut interrupted, mut tried) = (0, 0);
    for workload in [workload(), index_workload()] {
        let disk = SimDisk::new();
        let mut db = open(&disk).unwrap();
        let mut other = None;
        let mut before = contents(&mut db);
        for step in &workload {
            let Step::Commit(statements) = step else {
                continue;
            };
            if statements[0] == COMPACT {
                other = None;
            }
            let mut checks = 1;
            loop {
                db.interrupter().interrupt_after(checks);
                let result = commit(&mut db, statements);
                db.interrupter().interrupt_after(0);
                tried += 1;
                match result {
                    Ok(()) => break,
                    Err(Error::Interrupted) => {}
                    Err(e) => panic!("{statements:?}: {e}"),
                }
                interrupted += 1;
                assert_eq!(contents(&mut db), before, "{statements:?}, check {checks}");
                assert!(db.catalog.unfinished_indexes().is_empty());
                checks += 1 + checks / 25;
            }
            before = contents(&mut db);
            // Another session sees the same.
            let other = other.get_or_insert_with(|| open(&disk).unwrap());
            assert_eq!(contents(other), before);
        }
        drop(other);
        db.close().unwrap();
        assert!(!disk.has_folder());
    }
    assert!(
        interrupted > 1000 && interrupted < tried,
        "{interrupted}, {tried}"
    );
}

/// The same with queries that use a temporary file, in a transaction.
#[test]
fn interrupted_queries_leave_no_files() {
    let disk = SimDisk::new();
    let mut db = open(&disk).unwrap();
    db.execute("CREATE TABLE t (a INTEGER PRIMARY KEY, b TEXT)")
        .unwrap();
    for i in 0..30 {
        db.execute(&format!("INSERT INTO t VALUES ({i}, 'text {}')", i * 5 % 8))
            .unwrap();
    }
    let mut interrupted = 0;
    for checks in (1..).step_by(5) {
        db.interrupter().interrupt_after(checks);
        let result = query_with_little_memory(&mut db);
        db.interrupter().interrupt_after(0);
        assert!(disk.sessions_with_temporary_files().is_empty());
        match result {
            Ok(_) => break,
            Err(e) => assert!(matches!(e, Error::Interrupted), "{e}"),
        }
        interrupted += 1;
        if db.in_transaction() {
            let result = db.execute("SELECT 1");
            assert!(matches!(result, Err(Error::Aborted)), "{result:?}");
            db.execute("ROLLBACK").unwrap();
        }
    }
    assert!(interrupted > 100, "{interrupted}");
}
