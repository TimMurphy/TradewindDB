//! What is measured. Every engine gets the same SQL and the same values.

use std::sync::Barrier;
use std::time::{Duration, Instant};

use tradewinddb::Value;

use crate::Result;
use crate::engines::{Engine, Session};

/// How many sessions work at the same time in the last two measurements.
const SESSIONS: i64 = 4;
/// How many commits, which are slow because each waits for the disk.
const COMMITS: i64 = 200;

pub struct Measured {
    pub name: String,
    /// How many of whatever it does.
    pub count: i64,
    pub time: Duration,
    /// The same in each engine, if all did the same.
    pub digest: u64,
}

struct Work<'a> {
    session: &'a mut dyn Session,
    done: Vec<Measured>,
}

impl Work<'_> {
    fn measure(
        &mut self,
        name: &str,
        count: i64,
        action: impl FnOnce(&mut dyn Session) -> Result<u64>,
    ) -> Result<()> {
        let start = Instant::now();
        let digest =
            action(self.session).map_err(|error| format!("{name}: {}", crate::explain(&*error)))?;
        let time = start.elapsed();
        self.done.push(Measured {
            name: name.to_owned(),
            count,
            time,
            digest,
        });
        Ok(())
    }

    /// Measures a statement that runs once.
    fn once(&mut self, name: &str, count: i64, sql: &str) -> Result<()> {
        self.measure(name, count, |session| once(session, sql))
    }

    /// Measures a statement that runs once for each list of values.
    fn each(&mut self, name: &str, sql: &str, values: &[Vec<Value>]) -> Result<()> {
        self.measure(name, values.len() as i64, |session| {
            session.run(sql, values)
        })
    }
}

fn once(session: &mut dyn Session, sql: &str) -> Result<u64> {
    session.run(sql, &[Vec::new()])
}

/// A number that looks random, and is different for each `number`.
fn scattered(number: i64) -> i64 {
    (number.cast_unsigned().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 2).cast_signed()
}

fn ship(id: i64) -> Vec<Value> {
    let name = Value::Text(format!("ship number {id}"));
    vec![id.into(), scattered(id).into(), (id % 1000).into(), name]
}

const INSERT: &str = "INSERT INTO ships (id, code, port, name) VALUES ($1, $2, $3, $4)";
const BY_KEY: &str = "SELECT name FROM ships WHERE id = $1";

/// Runs all measurements on an empty database with so many rows, of which there have to be
/// at least 1,000.
pub fn run(engine: &dyn Engine, rows: i64) -> Result<Vec<Measured>> {
    let mut session = engine.connect()?;
    let mut work = Work {
        session: &mut *session,
        done: Vec::new(),
    };
    load(&mut work, rows)?;
    look_up(&mut work, rows)?;
    summarize(&mut work, rows)?;
    change(&mut work, rows)?;
    let mut done = work.done;
    together(engine, rows, &mut done)?;

    // Not measured, but all have to end up with the same rows.
    let sql = "SELECT id, code, port, name FROM ships ORDER BY id";
    done.push(Measured {
        name: "the rows at the end".to_owned(),
        count: 0,
        time: Duration::ZERO,
        digest: once(&mut *session, sql)?,
    });
    Ok(done)
}

fn load(work: &mut Work, rows: i64) -> Result<()> {
    for sql in [
        "CREATE TABLE ships (id BIGINT PRIMARY KEY, code BIGINT NOT NULL, port BIGINT, name TEXT)",
        "CREATE TABLE ports (id BIGINT PRIMARY KEY, name TEXT NOT NULL, country BIGINT NOT NULL)",
    ] {
        once(work.session, sql)?;
    }
    let ports: Vec<_> = (0..1000)
        .map(|id| vec![id.into(), format!("port {id}").into(), (id % 50).into()])
        .collect();
    once(work.session, "BEGIN")?;
    let insert = "INSERT INTO ports (id, name, country) VALUES ($1, $2, $3)";
    work.session.run(insert, &ports)?;
    once(work.session, "COMMIT")?;

    let ships: Vec<_> = (0..rows).map(ship).collect();
    let (first, others) = ships.split_at(COMMITS as usize);
    work.each("Insert a row and commit", INSERT, first)?;
    work.measure(
        "Insert rows, 10,000 in a transaction",
        others.len() as i64,
        |session| {
            let mut digest = 0_u64;
            for ships in others.chunks(10_000) {
                once(session, "BEGIN")?;
                digest = digest.rotate_left(1) ^ session.run(INSERT, ships)?;
                once(session, "COMMIT")?;
            }
            Ok(digest)
        },
    )?;
    work.once(
        "Build a unique index on random numbers",
        rows,
        "CREATE UNIQUE INDEX codes ON ships (code)",
    )?;
    work.once(
        "Build an index with two columns",
        rows,
        "CREATE INDEX calls ON ships (port, id)",
    )
}

fn look_up(work: &mut Work, rows: i64) -> Result<()> {
    let ids = || (0..20_000).map(|number| scattered(number) % rows);
    let keys: Vec<_> = ids().map(|id| vec![id.into()]).collect();
    work.each("Look up a row by key", BY_KEY, &keys)?;
    let codes: Vec<_> = ids().map(|id| vec![scattered(id).into()]).collect();
    work.each(
        "Look up a row by another index",
        "SELECT name FROM ships WHERE code = $1",
        &codes,
    )?;
    let ranges: Vec<_> = ids()
        .take(2_000)
        .map(|id| vec![id.into(), (id + 100).into()])
        .collect();
    work.each(
        "Read 100 rows in a range of keys",
        "SELECT id, name FROM ships WHERE id >= $1 AND id < $2 ORDER BY id",
        &ranges,
    )?;
    let ports: Vec<_> = (0..2_000).map(|id| vec![(id % 1000).into()]).collect();
    work.each(
        "Find the newest 10 ships of a port",
        "SELECT id, name FROM ships WHERE port = $1 ORDER BY id DESC LIMIT 10",
        &ports,
    )
}

fn summarize(work: &mut Work, rows: i64) -> Result<()> {
    work.once(
        "Add up a column of all rows",
        rows,
        "SELECT CAST(SUM(code % 10) AS BIGINT) FROM ships",
    )?;
    work.once(
        "Sort all rows and read them",
        rows,
        "SELECT id, name FROM ships ORDER BY code % 1000003, id",
    )?;
    work.once(
        "Group all rows by port",
        rows,
        "SELECT port, COUNT(*), CAST(SUM(code % 100) AS BIGINT) FROM ships GROUP BY port ORDER BY port",
    )?;
    work.once(
        "Join all rows with ports, and group",
        rows,
        "SELECT p.country, COUNT(*), CAST(SUM(s.code % 100) AS BIGINT)
         FROM ships s JOIN ports p ON p.id = s.port
         GROUP BY p.country ORDER BY p.country",
    )
}

fn change(work: &mut Work, rows: i64) -> Result<()> {
    let changes: Vec<_> = (0..COMMITS)
        .map(|number| vec![(number % 1000).into(), (scattered(number) % rows).into()])
        .collect();
    work.each(
        "Change a row and commit",
        "UPDATE ships SET port = $1 WHERE id = $2",
        &changes,
    )?;
    work.once(
        "Change one row of ten at once",
        rows / 10,
        "UPDATE ships SET port = port + 1 WHERE id % 10 = 0",
    )?;
    work.once(
        "Delete one row of ten at once",
        rows / 10,
        "DELETE FROM ships WHERE id % 10 = 5",
    )
}

/// Several sessions at the same time, each in a thread of its own.
fn together(engine: &dyn Engine, rows: i64, done: &mut Vec<Measured>) -> Result<()> {
    let keys = |session: i64| {
        (0..10_000)
            .map(|number| vec![(scattered(number * SESSIONS + session) % rows).into()])
            .collect()
    };
    let new = |session: i64| {
        (0..COMMITS)
            .map(|number| ship(rows + number * SESSIONS + session))
            .collect()
    };
    let name = format!("Look up a row by key, {SESSIONS} sessions");
    done.push(in_sessions(engine, name, BY_KEY, keys)?);
    let name = format!("Insert a row and commit, {SESSIONS} sessions");
    done.push(in_sessions(engine, name, INSERT, new)?);
    Ok(())
}

fn in_sessions(
    engine: &dyn Engine,
    name: String,
    sql: &str,
    values: impl Fn(i64) -> Vec<Vec<Value>>,
) -> Result<Measured> {
    let mut sessions = Vec::new();
    for number in 0..SESSIONS {
        sessions.push((engine.connect()?, values(number)));
    }
    let count = sessions.iter().map(|(_, values)| values.len() as i64).sum();
    let barrier = Barrier::new(sessions.len() + 1);
    let barrier = &barrier;
    let (time, digests) = std::thread::scope(|scope| {
        let threads: Vec<_> = sessions
            .iter_mut()
            .map(|(session, values)| {
                scope.spawn(move || {
                    barrier.wait();
                    session.run(sql, values)
                })
            })
            .collect();
        // Nobody begins before this thread is here too. After the barrier, the others could
        // have done some of the work before this one gets to look at the clock.
        let start = Instant::now();
        barrier.wait();
        let digests: Vec<_> = threads.into_iter().map(|thread| thread.join()).collect();
        (start.elapsed(), digests)
    });
    let mut digest = 0_u64;
    for result in digests {
        let result = result.map_err(|_| format!("{name}: a thread panicked"))?;
        digest = digest.rotate_left(1)
            ^ result.map_err(|error| format!("{name}: {}", crate::explain(&*error)))?;
    }
    Ok(Measured {
        name,
        count,
        time,
        digest,
    })
}
