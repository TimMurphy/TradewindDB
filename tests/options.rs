//! Tests of the settings for opening a database.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use tradewinddb::{Database, Error, Options, QueryResult, Value};

/// A folder for a test's files, deleted when dropped.
struct TempFolder(PathBuf);

impl TempFolder {
    fn new(name: &str) -> TempFolder {
        let name = format!("tradewind-options-{}-{name}", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir(&path).unwrap();
        TempFolder(path)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// The names of what is in it.
    fn names(&self) -> Vec<String> {
        let entries = std::fs::read_dir(&self.0).unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names.collect();
        names.sort();
        names
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        set_writable(&self.0, true);
        for name in self.names() {
            set_writable(&self.file(&name), true);
        }
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn set_writable(path: &PathBuf, is_writable: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let bits = permissions.mode() & !0o200;
        permissions.set_mode(if is_writable {
            bits | 0o200
        } else {
            bits & !0o222
        });
    }
    #[cfg(not(unix))]
    permissions.set_readonly(!is_writable);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// An administrator can write anything, and then these tests make no sense.
fn can_write_anyway(path: &PathBuf) -> bool {
    std::fs::OpenOptions::new().write(true).open(path).is_ok()
}

fn read_only() -> Options {
    Options::new().read_only(true)
}

fn count(db: &mut Database) -> Value {
    match db.execute("SELECT COUNT(*) FROM t").unwrap() {
        QueryResult::Rows { rows, .. } => rows[0][0].clone(),
        other => panic!("{other:?}"),
    }
}

/// Creates `t` with 2,000 rows.
fn create(path: &PathBuf) {
    let mut db = Database::open(path).unwrap();
    let rows: Vec<_> = (0..2000)
        .map(|id| format!("({id}, 'name {}')", id * 7 % 2000))
        .collect();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
        .unwrap();
    db.execute("CREATE INDEX names ON t (name)").unwrap();
    db.execute(&format!("INSERT INTO t VALUES {}", rows.join(", ")))
        .unwrap();
    db.close().unwrap();
}

#[test]
fn nothing_is_changed_if_only_reading() {
    let folder = TempFolder::new("read");
    let path = folder.file("a");
    create(&path);
    let mut other = Database::open(&path).unwrap();
    let mut db = read_only().open(&path).unwrap();
    for sql in [
        "INSERT INTO t VALUES (-1, '')",
        "INSERT INTO t VALUES (-1, '') RETURNING id",
        "UPDATE t SET name = '' WHERE id = -1",
        "DELETE FROM t",
        "CREATE TABLE u (a INTEGER)",
        "CREATE TABLE IF NOT EXISTS t (a INTEGER)",
        "DROP TABLE IF EXISTS u",
        "ALTER TABLE t RENAME TO u",
        "ALTER INDEX names RENAME TO other",
        "CREATE INDEX i ON t (id)",
        "DROP INDEX names",
        "REINDEX INDEX names",
        "REINDEX TABLE t",
        "CREATE VIEW v AS SELECT 1",
        "DROP VIEW IF EXISTS v",
    ] {
        let result = db.execute(sql);
        assert!(matches!(result, Err(Error::ReadOnly)), "{sql}: {result:?}");
        assert!(db.query(sql, &[]).is_err(), "{sql}");
        db.execute("BEGIN").unwrap();
        count(&mut db);
        let result = db.execute(sql);
        assert!(result.is_err(), "{sql}");
        db.execute("ROLLBACK").unwrap();
    }
    assert!(matches!(db.compact(), Err(Error::ReadOnly)));

    // Others go on, and everything that only reads works.
    other.execute("DELETE FROM t WHERE id = 0").unwrap();
    assert_eq!(count(&mut db), Value::Integer(1999));
    db.execute("EXPLAIN DELETE FROM t").unwrap();
    db.transaction(|db| db.execute("SELECT 1").map(|_| ()))
        .unwrap();
    assert_eq!(db.check().unwrap(), []);
    assert_eq!(db.dump(Vec::new()).unwrap(), []);
    db.back_up(folder.file("b")).unwrap();
    assert_eq!(
        count(&mut Database::open(folder.file("b")).unwrap()),
        Value::Integer(1999)
    );
    // It can be the last to close the database.
    other.close().unwrap();
    db.close().unwrap();
    assert_eq!(folder.names(), ["a", "b"]);
}

#[test]
fn only_what_is_there_is_read() {
    let folder = TempFolder::new("missing");
    let path = folder.file("a");
    let result = read_only().open(&path).map(|_| ());
    assert!(
        matches!(&result, Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound),
        "{result:?}"
    );
    assert_eq!(folder.names(), [""; 0]);
    std::fs::write(&path, "").unwrap();
    for is_writable in [true, false] {
        set_writable(&path, is_writable);
        let result = read_only().open(&path).map(|_| ());
        assert!(matches!(result, Err(Error::Corrupt(_))), "{result:?}");
        assert_eq!(folder.names(), ["a"]);
        assert_eq!(std::fs::read(&path).unwrap(), []);
    }
    set_writable(&path, true);
    drop(Database::open(&path).unwrap());
    drop(read_only().open(&path).unwrap());
}

#[test]
fn files_that_cannot_be_written_are_read() {
    let folder = TempFolder::new("permissions");
    let path = folder.file("a");
    create(&path);
    let before = std::fs::read(&path).unwrap();
    set_writable(&path, false);
    if can_write_anyway(&path) {
        return;
    }
    let result = Database::open(&path).map(|_| ());
    assert!(
        matches!(&result, Err(Error::Io(e)) if e.kind() == ErrorKind::PermissionDenied),
        "{result:?}"
    );
    let mut db = read_only().statement_memory(1000).open(&path).unwrap();
    let mut second = read_only().open(&path).unwrap();
    assert_eq!(folder.names(), ["a"]);
    for db in [&mut db, &mut second] {
        assert_eq!(count(db), Value::Integer(2000));
        // This doesn't fit in the memory of the first one.
        let sql = "SELECT a.name, COUNT(*) FROM t a JOIN t b ON a.name = b.name \
                   GROUP BY a.name ORDER BY a.name DESC";
        let result = db.execute(sql).unwrap();
        let QueryResult::Rows { rows, .. } = result else {
            panic!("{result:?}");
        };
        assert_eq!(rows.len(), 2000);
        assert_eq!(rows[0], [Value::from("name 999"), Value::Integer(1)]);
        assert!(matches!(db.execute("DELETE FROM t"), Err(Error::ReadOnly)));
        assert!(matches!(db.compact(), Err(Error::ReadOnly)));
        assert_eq!(db.check().unwrap(), []);
    }
    db.back_up(folder.file("b")).unwrap();
    assert_eq!(folder.names(), ["a", "b"]);

    // Nobody can write it until both are closed.
    set_writable(&path, true);
    db.close().unwrap();
    let result = Database::open(&path).map(|_| ());
    assert!(matches!(result, Err(Error::Locked)), "{result:?}");
    // But whoever could can still read it.
    let mut third = read_only().open(&path).unwrap();
    assert_eq!(count(&mut third), Value::Integer(2000));
    drop(third);
    assert_eq!(count(&mut second), Value::Integer(2000));
    drop(second);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(folder.names(), ["a", "b"]);

    // Nor can it be read like this while somebody can change it.
    let mut db = Database::open(&path).unwrap();
    db.execute("DELETE FROM t WHERE id = 0").unwrap();
    set_writable(&path, false);
    let error = read_only().open(&path).map(|_| ()).unwrap_err().to_string();
    assert!(error.contains("a-lock"), "{error}");
    set_writable(&path, true);
    db.close().unwrap();
    set_writable(&path, false);
    let mut db = read_only().open(&path).unwrap();
    assert_eq!(count(&mut db), Value::Integer(1999));
}

/// That only matters to those who open it later.
#[test]
fn a_file_can_become_read_only_while_it_is_open() {
    let folder = TempFolder::new("becomes");
    let path = folder.file("a");
    create(&path);
    let mut writer = Database::open(&path).unwrap();
    let mut reader = read_only().open(&path).unwrap();
    set_writable(&path, false);
    // This makes the log, which the other then has to open.
    writer.execute("DELETE FROM t WHERE id = 5").unwrap();
    assert_eq!(count(&mut reader), Value::Integer(1999));
    writer.close().unwrap();
    reader.close().unwrap();
    set_writable(&path, true);
}

/// Somebody who can't write opens the database again and again, while others change and
/// compact it.
#[test]
fn readers_and_writers_take_turns() {
    let folder = TempFolder::new("turns");
    let path = folder.file("a");
    create(&path);
    // The permission to write to the file decides, which a test can't take from only some
    // of its threads. It is always gone when the reader opens the file, and there again for
    // the writers, who try until they get it.
    set_writable(&path, false);
    if can_write_anyway(&path) {
        return;
    }
    let start = Instant::now();
    let (reads, writes) = (AtomicI64::new(0), AtomicI64::new(0));
    // A busy computer can take longer until each has had a turn.
    let goes_on = || {
        let had_turns = reads.load(Relaxed) > 0 && writes.load(Relaxed) > 0;
        start.elapsed() < Duration::from_secs(if had_turns { 1 } else { 60 })
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while goes_on() {
                set_writable(&path, true);
                let db = Database::open(&path);
                set_writable(&path, false);
                let Ok(mut db) = db else { continue };
                db.execute("DELETE FROM t WHERE id = (SELECT MIN(id) FROM t)")
                    .unwrap();
                // Windows doesn't replace a file that can't be written.
                if cfg!(unix) {
                    match db.compact() {
                        Ok(()) | Err(Error::InUse) => {}
                        Err(e) => panic!("{e}"),
                    }
                }
                db.close().unwrap();
                writes.fetch_add(1, Relaxed);
            }
        });
        let mut before = 2000;
        while goes_on() {
            let Ok(mut db) = read_only().open(&path) else {
                continue;
            };
            let Value::Integer(found) = count(&mut db) else {
                panic!();
            };
            assert!(found <= before, "{found} after {before}");
            before = found;
            assert_eq!(db.check().unwrap(), []);
            reads.fetch_add(1, Relaxed);
        }
    });
    let writes = writes.into_inner();
    assert!(reads.into_inner() > 0 && writes > 0);
    set_writable(&path, true);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(count(&mut db), Value::Integer(2000 - writes));
}

/// On a read-only file system, the file may be writable, but not the directory.
#[cfg(unix)]
#[test]
fn directories_that_cannot_be_written_are_fine_for_reading() {
    let folder = TempFolder::new("directory");
    let path = folder.file("a");
    create(&path);
    set_writable(&folder.0, false);
    if std::fs::write(folder.file("b"), "").is_ok() {
        return;
    }
    assert!(matches!(Database::open(&path), Err(Error::Io(_))));
    let mut db = read_only().open(&path).unwrap();
    assert_eq!(count(&mut db), Value::Integer(2000));
    assert!(matches!(db.execute("DELETE FROM t"), Err(Error::ReadOnly)));
    drop(db);
    set_writable(&folder.0, true);
    Database::open(&path).unwrap().close().unwrap();
}

#[test]
fn any_size_works() {
    let folder = TempFolder::new("sizes");
    let sizes = [0, 1, 5000, 1 << 20, usize::MAX];
    for (number, cache) in sizes.into_iter().enumerate() {
        for (place, memory) in sizes.into_iter().enumerate().skip(number % 2).step_by(2) {
            let log = sizes[(number + place) % sizes.len()] as u64;
            let path = folder.file(&format!("{number}-{place}"));
            let options = Options::new()
                .cache_size(cache)
                .statement_memory(memory)
                .log_size(log);
            let mut db = options.open(&path).unwrap();
            db.execute_script(
                "CREATE TABLE t (id INTEGER GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n INTEGER);
                 INSERT INTO t (n) VALUES (1), (2), (3), (4), (5), (6), (7), (8), (9), (10);
                 INSERT INTO t (n) SELECT a.n FROM t a, t b;
                 INSERT INTO t (n) SELECT a.n FROM t a, t b WHERE b.id < 10;
                 UPDATE t SET n = n + 1 WHERE id % 2 = 0;
                 DELETE FROM t WHERE id % 10 = 0;",
            )
            .unwrap();
            let sql = "SELECT COUNT(*), SUM(n) FROM (SELECT DISTINCT a.id, a.n FROM t a \
                       JOIN t b ON a.n = b.n ORDER BY a.id) s";
            let found = db.execute(sql).unwrap();
            let expected = db.execute("SELECT COUNT(*), SUM(n) FROM t").unwrap();
            let (QueryResult::Rows { rows: a, .. }, QueryResult::Rows { rows: b, .. }) =
                (found, expected)
            else {
                panic!();
            };
            assert_eq!(a, b);
            assert_eq!(db.check().unwrap(), []);
            db.close().unwrap();
        }
    }
}

/// A log is copied to the file once it is as large as the setting says.
#[test]
fn the_size_of_the_log_can_be_set() {
    let folder = TempFolder::new("log");
    let changes = |log_size| {
        let path = folder.file(&format!("{log_size}"));
        create(&path);
        let length = || std::fs::metadata(&path).unwrap().len();
        let mut db = Options::new().log_size(log_size).open(&path).unwrap();
        let (before, mut count) = (length(), 0);
        db.execute("CREATE TABLE u (text TEXT)").unwrap();
        while length() == before && count < 100 {
            let rows = vec![format!("('{}')", "x".repeat(900)); 100].join(", ");
            db.execute(&format!("INSERT INTO u VALUES {rows}")).unwrap();
            count += 1;
        }
        count
    };
    let (small, large) = (changes(100_000), changes(1_000_000));
    assert!((1..5).contains(&small), "{small}");
    assert!((8..30).contains(&large), "{large}");
    assert_eq!(changes(u64::MAX), 100);
}

fn rows(db: &mut Database, sql: &str) -> Result<Vec<Vec<Value>>, Error> {
    match db.execute(sql)? {
        QueryResult::Rows { rows, .. } => Ok(rows),
        other => panic!("{other:?}"),
    }
}

/// A commit that doesn't wait for the disk is there for everybody all the same.
#[test]
fn commits_need_not_wait_for_the_disk() {
    let folder = TempFolder::new("no-wait");
    let path = folder.file("t.tradewind");
    let options = Options::new().wait_for_disk(false).log_size(20_000);
    let mut db = options.open(&path).unwrap();
    db.execute("CREATE TABLE t (n INTEGER PRIMARY KEY, text TEXT)")
        .unwrap();
    let mut other = options.open(&path).unwrap();
    for n in 0..300 {
        let db = if n % 2 == 0 { &mut db } else { &mut other };
        db.execute(&format!("INSERT INTO t VALUES ({n}, 'ship number {n}')"))
            .unwrap();
    }
    other.execute("CREATE INDEX texts ON t (text)").unwrap();
    assert_eq!(count(&mut db), Value::Integer(300));
    drop((db, other));
    assert_eq!(folder.names(), ["t.tradewind"]);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(count(&mut db), Value::Integer(300));
    assert!(db.check().unwrap().is_empty());
}

/// A query that sums up a large table gives the same with any number of threads.
#[test]
fn threads_change_no_results() {
    let folder = TempFolder::new("threads");
    let path = folder.file("t.tradewind");
    let mut db = Options::new().wait_for_disk(false).open(&path).unwrap();
    db.execute("CREATE TABLE ports (id INTEGER PRIMARY KEY, country TEXT NOT NULL)")
        .unwrap();
    db.execute("CREATE TABLE t (n INTEGER PRIMARY KEY, port INTEGER, size REAL, text TEXT)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    for id in 0..40 {
        db.execute(&format!(
            "INSERT INTO ports VALUES ({id}, 'country {}')",
            id % 7
        ))
        .unwrap();
    }
    for n in 0..40_000 {
        let port = match n % 50 {
            0 => "NULL".to_owned(),
            _ => (n * 7 % 45).to_string(),
        };
        let sql = format!(
            "INSERT INTO t VALUES ({n}, {port}, {}.5, 'a ship with a long name, number {}')",
            n % 13,
            n % 1000
        );
        db.execute(&sql).unwrap();
    }
    db.execute("COMMIT").unwrap();
    drop(db);

    let queries = [
        "SELECT COUNT(*), SUM(n), MIN(n), MAX(text), COUNT(port), AVG(n % 10) FROM t",
        "SELECT SUM(n) FROM t WHERE n % 3 = 1 AND text LIKE '%7'",
        "SELECT port, COUNT(*), SUM(n % 100), MIN(text), MAX(n) FROM t GROUP BY port",
        "SELECT text, COUNT(*) FROM t GROUP BY text HAVING COUNT(*) > 39",
        "SELECT n % 5000, COUNT(DISTINCT port), SUM(size) FROM t GROUP BY n % 5000",
        "SELECT p.country, COUNT(*), SUM(t.n % 100) FROM t JOIN ports p ON p.id = t.port
         GROUP BY p.country",
        "SELECT p.country, COUNT(*), COUNT(p.id) FROM t LEFT JOIN ports p ON p.id = t.port
         GROUP BY p.country",
        "SELECT port, SUM(100 / (n - 39999)) FROM t GROUP BY port",
        "SELECT COUNT(*) FROM t WHERE n < 0",
        "SELECT port, MIN(size), MAX(size), COUNT(size) FROM t GROUP BY port",
        "SELECT AVG(size), SUM(size) FROM t",
        "SELECT COUNT(*), MAX(t.n) FROM ports p JOIN t ON t.port = p.id WHERE p.id > 100",
    ];
    let mut results = Vec::new();
    for threads in [1, 2, 8] {
        let mut db = Options::new().threads(threads).open(&path).unwrap();
        let found = queries.map(|sql| {
            // Groups come in the order in which their first rows do, whoever reads them.
            rows(&mut db, sql).map_err(|e| e.to_string())
        });
        results.push(found);
        if threads > 1 {
            // Changes that aren't committed yet are seen, too.
            db.execute("BEGIN").unwrap();
            db.execute("UPDATE t SET port = 3 WHERE n % 50 = 0")
                .unwrap();
            let found = rows(&mut db, "SELECT port, COUNT(*) FROM t GROUP BY port").unwrap();
            assert_eq!(found.len(), 45);
            let three = found
                .iter()
                .find(|row| row[0] == Value::Integer(3))
                .unwrap();
            assert_eq!(three[1], Value::Integer(800 + 889));
            db.execute("ROLLBACK").unwrap();
        }
    }
    assert!(results[0][0].is_ok() && results[0][7].is_err());
    assert_eq!(results[0], results[1]);
    assert_eq!(results[0], results[2]);
}
