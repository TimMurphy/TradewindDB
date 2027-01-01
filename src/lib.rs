//! TradewindDB: an embeddable SQL database engine written from scratch.
//!
//! ```
//! use tradewinddb::{Database, QueryResult, Value};
//!
//! # let path = std::env::temp_dir().join(format!("tradewind-doc-{}.tradewind", std::process::id()));
//! # let _ = std::fs::remove_file(&path);
//! let mut db = Database::open(&path)?;
//! db.execute("CREATE TABLE ports (name TEXT NOT NULL, depth INTEGER)")?;
//! db.execute("INSERT INTO ports VALUES ('Lisbon', 17), ('Macau', 4)")?;
//! let result = db.execute("SELECT name FROM ports WHERE depth > 10")?;
//! assert_eq!(
//!     result,
//!     QueryResult::Rows {
//!         columns: vec!["name".into()],
//!         rows: vec![vec![Value::Text("Lisbon".into())]],
//!     }
//! );
//! # drop(db);
//! # std::fs::remove_file(&path)?;
//! # Ok::<(), tradewinddb::Error>(())
//! ```

#![forbid(unsafe_code)]

mod build;
mod catalog;
mod changes;
mod error;
mod exec;
mod expr;
mod group;
mod interrupt;
mod lookup;
mod prepared;
mod query;
mod rows;
mod runs;
mod sql;
mod storage;
#[cfg(test)]
mod testing;
mod value;

use std::path::Path;
use std::time::Duration;

pub use error::{Error, Result};
pub use exec::QueryResult;
pub use interrupt::Interrupter;
pub use prepared::{Prepared, Sql};
pub use rows::{Column, Row, Rows};
pub use value::{DataType, FromValue, Value};

use catalog::Catalog;
use changes::Changes;
use query::{Query, Source, Step};
use sql::ast::{Command, Statement};
use storage::disk::{Disk, RealDisk};
use storage::pager::Pager;

/// How long to wait for other transactions, unless a program changes it.
const WAIT_LIMIT: Duration = Duration::from_secs(10);

/// A session with an open database file.
///
/// Any number of these can have the same file open, in one program or in
/// several. To use a database from several threads, open it in each of them.
///
/// Transactions see the database as it was at their `BEGIN`, plus their own
/// changes. They only get in each other's way if they change the same row, use
/// the same key in a table with a `PRIMARY KEY` or a unique index, or create
/// or drop something with the same name. Then the second waits until the first
/// has ended, and if that was committed, fails with [`Error::Conflict`]. So does
/// a transaction with rows that don't fit an index that was created since its
/// `BEGIN`.
pub struct Database {
    pager: Pager,
    catalog: Catalog,
    /// What the current transaction has changed.
    changes: Changes,
    transaction: Transaction,
    /// Whether a query has begun and not ended.
    reading: bool,
    wait_limit: Option<Duration>,
    /// How many rows each commit adds to an index that is being built.
    build_rows: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transaction {
    /// Each statement is committed by itself.
    None,
    Open,
    /// An error has undone the transaction, but it hasn't been ended yet.
    Aborted,
}

impl Database {
    /// Opens a database file, creating it if it doesn't exist. If the last
    /// program to use it crashed, this recovers all that was committed.
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        Database::open_on(Box::new(RealDisk::open(path.as_ref())?))
    }

    fn open_on(disk: Box<dyn Disk>) -> Result<Database> {
        let mut pager = Pager::open(disk)?;
        pager.begin()?;
        let catalog = Catalog::load(&mut pager)?;
        pager.end();
        let mut db = Database {
            pager,
            catalog,
            changes: Changes::default(),
            transaction: Transaction::None,
            reading: false,
            wait_limit: Some(WAIT_LIMIT),
            build_rows: build::ROWS,
        };
        db.remove_abandoned_indexes();
        Ok(db)
    }

    /// Removes indexes whose sessions were closed or killed while they were
    /// building them. They do no harm, other than taking up space and time, so
    /// if this doesn't work, it is left to the next session.
    fn remove_abandoned_indexes(&mut self) {
        // This can come after an interruption, and nobody may interrupt it again.
        let interrupter = self.pager.set_interrupter(Interrupter::default());
        for name in self.catalog.unfinished_indexes() {
            // The name of one that is still being built is claimed.
            self.pager.set_wait(Some(Duration::ZERO));
            let result = self.begin().and_then(|()| {
                // It may have been finished since the catalog was read. If that
                // happens after this, dropping it is a conflict.
                if !self.catalog.unfinished_indexes().contains(&name) {
                    return Ok(());
                }
                self.catalog.drop_index(&mut self.pager, &name)?;
                self.commit()
            });
            if result.is_err() {
                self.rollback();
            }
            self.pager.end();
        }
        self.pager.set_interrupter(interrupter);
    }

    /// Sets how long a statement may wait for other transactions that have
    /// changed the same rows, keys or names, before it fails with
    /// [`Error::Timeout`]. `None` is for as long as it takes. It is 10 seconds
    /// unless this is called.
    pub fn set_wait_limit(&mut self, limit: Option<Duration>) {
        self.wait_limit = limit;
    }

    /// Runs one SQL statement, which may end with a semicolon.
    ///
    /// When this returns `Ok`, any changes are durable: they survive a crash
    /// or a power failure. If the statement fails, it changes nothing, except
    /// that with [`Error::Uncertain`] it may have been committed. After some
    /// disk errors, every later call fails until the database is
    /// reopened, which recovers all that was committed.
    ///
    /// `BEGIN` starts a transaction, whose changes only become durable, all
    /// together, when `COMMIT` returns `Ok`. `ROLLBACK` undoes them instead.
    /// Any error during a transaction aborts it, which also undoes them. From
    /// then on every statement but `ROLLBACK` fails with [`Error::Aborted`].
    /// A transaction's changes are held in memory until it ends.
    ///
    /// `CREATE INDEX` can't be part of a transaction, because it takes several
    /// commits, between which others can commit too. If the program is killed
    /// before the last one, there is no index.
    ///
    /// A transaction that fails with [`Error::Conflict`] has to be run again.
    /// This does that by itself for a statement outside a transaction.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        self.execute_with(sql, &[])
    }

    /// Like [`execute`](Database::execute), with values for the parameters of
    /// the statement, which is either SQL text or a [`Prepared`] statement.
    ///
    /// A parameter can be used wherever a value can. Use it for anything that
    /// comes from outside the program: whatever is in such a value, it is never
    /// taken for SQL. Each `?` stands for the next value. With `?1`, `?2` and so
    /// on, which can't be mixed with `?`, a value can be used more than once.
    ///
    /// ```
    /// use tradewinddb::{Database, QueryResult, Value};
    ///
    /// # let path = std::env::temp_dir().join(format!("tradewind-doc-with-{}.tradewind", std::process::id()));
    /// # let _ = std::fs::remove_file(&path);
    /// # let mut db = Database::open(&path)?;
    /// # db.execute("CREATE TABLE ports (name TEXT NOT NULL, depth INTEGER)")?;
    /// let name = Value::Text("Saint John's".into());
    /// let result = db.execute_with("INSERT INTO ports VALUES (?, ?)", &[name, Value::Null])?;
    /// assert_eq!(result, QueryResult::Inserted(1));
    /// # drop(db);
    /// # std::fs::remove_file(&path)?;
    /// # Ok::<(), tradewinddb::Error>(())
    /// ```
    pub fn execute_with(&mut self, sql: impl Sql, values: &[Value]) -> Result<QueryResult> {
        self.execute_command(&|| sql.command(values))
    }

    /// Runs a `SELECT`, and returns its rows one at a time, so that the result
    /// doesn't have to fit in memory. Parameters work as in
    /// [`execute_with`](Database::execute_with).
    ///
    /// ```
    /// use tradewinddb::Database;
    ///
    /// # let path = std::env::temp_dir().join(format!("tradewind-doc-query-{}.tradewind", std::process::id()));
    /// # let _ = std::fs::remove_file(&path);
    /// # let mut db = Database::open(&path)?;
    /// # db.execute("CREATE TABLE ports (name TEXT NOT NULL, depth INTEGER)")?;
    /// # db.execute("INSERT INTO ports VALUES ('Lisbon', 17), ('Macau', 4)")?;
    /// for row in db.query("SELECT name, depth FROM ports WHERE depth > ?", &[5.into()])? {
    ///     let row = row?;
    ///     let name: String = row.get("name")?;
    ///     let depth: Option<i64> = row.get("depth")?;
    ///     assert_eq!((&name[..], depth), ("Lisbon", Some(17)));
    /// }
    /// # drop(db);
    /// # std::fs::remove_file(&path)?;
    /// # Ok::<(), tradewinddb::Error>(())
    /// ```
    pub fn query(&mut self, sql: impl Sql, values: &[Value]) -> Result<Rows<'_>> {
        self.prepare_to_run()?;
        if self.transaction == Transaction::Aborted {
            return Err(Error::Aborted);
        }
        match self.start_query(&sql, values) {
            Ok(query) => Ok(Rows::new(self, query.columns, query.step)),
            Err(e) => {
                self.undo();
                Err(e)
            }
        }
    }

    fn start_query(&mut self, sql: &impl Sql, values: &[Value]) -> Result<Query> {
        let Command::Statement(Statement::Select(select)) = sql.command(values)? else {
            return Err(Error::Semantic(
                "only a SELECT has rows to read, so use execute for this statement".into(),
            ));
        };
        if self.transaction == Transaction::None {
            self.begin()?;
        }
        let query = query::plan(&self.catalog, *select)?;
        self.reading = true;
        Ok(query)
    }

    /// The next row of the query that is being read.
    fn next_row(&mut self, step: &mut dyn Step) -> Result<Option<Vec<Value>>> {
        self.pager.interrupter().check()?;
        step.next(&mut Source {
            pager: &mut self.pager,
            changes: &self.changes,
        })
    }

    /// Ends the query that is being read.
    fn end_query(&mut self, failed: bool) {
        self.reading = false;
        if failed {
            self.undo();
        } else if self.transaction == Transaction::None {
            self.pager.end();
        } else {
            self.pager.remove_temporary();
        }
    }

    /// Returns what stops the statements of this `Database` from other threads,
    /// for as long as it exists.
    pub fn interrupter(&self) -> Interrupter {
        self.pager.interrupter().clone()
    }

    /// Comes before every statement.
    fn prepare_to_run(&mut self) -> Result<()> {
        // `Rows` does this when it is dropped, but a program can leak it.
        if self.reading {
            self.end_query(false);
        }
        self.pager.interrupter().clear();
        self.pager.check_usable()
    }

    /// Undoes what a statement has done that failed.
    fn undo(&mut self) {
        self.rollback();
        if self.transaction == Transaction::Open {
            self.transaction = Transaction::Aborted;
        }
    }

    /// Runs what `command` returns, which is called again if it has to run again.
    fn execute_command(&mut self, command: &dyn Fn() -> Result<Command>) -> Result<QueryResult> {
        self.prepare_to_run()?;
        if self.transaction == Transaction::Aborted {
            let Ok(Command::Rollback) = command() else {
                return Err(Error::Aborted);
            };
            self.transaction = Transaction::None;
            return Ok(QueryResult::RolledBack);
        }

        let result = self.run(command);
        if result.is_err() {
            self.undo();
        }
        result
    }

    /// Whether a transaction has been started and not ended. One that was
    /// aborted by an error counts until `ROLLBACK`.
    pub fn in_transaction(&self) -> bool {
        self.transaction != Transaction::None
    }

    /// Runs a statement. If it fails, the caller rolls back.
    fn run(&mut self, command: &dyn Fn() -> Result<Command>) -> Result<QueryResult> {
        let open = self.transaction == Transaction::Open;
        let first = command()?;
        self.pager.set_wait(self.wait_limit);
        match first {
            Command::Begin if open => Err(Error::Semantic("a transaction is already open".into())),
            Command::Begin => {
                self.begin()?;
                self.transaction = Transaction::Open;
                Ok(QueryResult::Begun)
            }
            Command::Commit | Command::Rollback if !open => {
                Err(Error::Semantic("no transaction is open".into()))
            }
            Command::Commit => {
                self.commit()?;
                self.pager.end();
                self.transaction = Transaction::None;
                Ok(QueryResult::Committed)
            }
            Command::Rollback => {
                self.rollback();
                self.transaction = Transaction::None;
                Ok(QueryResult::RolledBack)
            }
            Command::Statement(Statement::CreateIndex { .. }) if open => Err(Error::Semantic(
                "CREATE INDEX can't be part of a transaction".into(),
            )),
            Command::Statement(statement) if open => self.run_statement(statement),
            Command::Statement(statement) => self.run_alone(statement, command),
        }
    }

    fn run_statement(&mut self, statement: Statement) -> Result<QueryResult> {
        exec::execute(
            &mut self.pager,
            &mut self.catalog,
            &mut self.changes,
            statement,
        )
    }

    /// Runs a statement as a transaction of its own. If that conflicts with
    /// another, runs it again, because nobody has seen anything of it yet.
    fn run_alone(
        &mut self,
        mut statement: Statement,
        command: &dyn Fn() -> Result<Command>,
    ) -> Result<QueryResult> {
        loop {
            self.begin()?;
            match self.run_statement(statement) {
                Err(Error::Conflict(_)) => {
                    // If it has the rows, nobody is left to wait for. Otherwise
                    // it gave them up because of a circle.
                    if !self.pager.has_claims() && self.pager.waited_too_long() {
                        return Err(Error::Timeout);
                    }
                    // The rows stay claimed. Otherwise a statement that
                    // changes many could conflict again every time.
                    self.pager.end_snapshot();
                    self.catalog.rollback();
                    self.changes.clear();
                }
                result => {
                    let result = result?;
                    let index = self.catalog.created_index().map(String::from);
                    match self.commit() {
                        // Somebody has just finished an index. That wasn't
                        // waited for, so it doesn't count as a timeout.
                        Err(Error::Conflict(_)) => {}
                        Err(e) => return Err(e),
                        Ok(()) => {
                            if let Some(name) = index {
                                self.build(&name)?;
                            }
                            self.pager.end();
                            return Ok(result);
                        }
                    }
                }
            }
            // Conflicts are rare, so this is better than keeping a copy of
            // every statement, which can be large.
            let Command::Statement(again) = command()? else {
                unreachable!("this was a statement before");
            };
            statement = again;
        }
    }

    /// Adds all rows of its table to an index that has just been created, and
    /// whose name is still claimed.
    fn build(&mut self, name: &str) -> Result<()> {
        loop {
            match self.build_step(name) {
                Ok(true) => return Ok(()),
                Ok(false) => self.pager.pause(build::PAUSE),
                Err(e) => {
                    self.rollback();
                    if self.pager.check_usable().is_ok() {
                        self.remove_abandoned_indexes();
                    }
                    return Err(e);
                }
            }
        }
    }

    /// Makes one commit of a build. Returns whether it was the last.
    fn build_step(&mut self, name: &str) -> Result<bool> {
        let Some((table, index)) = self.catalog.index(name) else {
            return Err(Error::corrupt("an index has gone missing"));
        };
        self.pager.begin()?;
        self.pager.start_writing()?;
        let step = build::step(&mut self.pager, table, index, self.build_rows)?;
        self.pager
            .commit_part(matches!(step, build::Step::Partial))?;
        match step {
            build::Step::Partial => Ok(false),
            build::Step::Finished => Ok(true),
            build::Step::Removed(e) => Err(e),
        }
    }

    /// Takes a snapshot of the database as it is now.
    fn begin(&mut self) -> Result<()> {
        self.pager.begin()?;
        if !self.catalog.is_current(&self.pager) {
            self.catalog = Catalog::load(&mut self.pager)?;
        }
        Ok(())
    }

    /// Saves the changes of the transaction, and ends it. If this fails, they
    /// are forgotten.
    fn commit(&mut self) -> Result<()> {
        let result = self.apply_and_commit();
        if result.is_err() {
            self.rollback();
        }
        if let Err(Error::Conflict(_)) = result {
            // The next snapshot has to have what this conflicts with.
            self.pager.settle()?;
        }
        result
    }

    fn apply_and_commit(&mut self) -> Result<()> {
        if self.changes.is_empty() && !self.catalog.has_changes() {
            return Ok(());
        }
        self.pager.start_writing()?;
        let is_current = self.catalog.is_current(&self.pager);
        self.catalog.apply(&mut self.pager)?;
        // This also has what was just applied.
        let newest = match is_current {
            true => None,
            false => Some(Catalog::load(&mut self.pager)?),
        };
        let version = self.pager.schema_version();
        // If this makes an index fail, the version changes once more, and the
        // next transaction reads the catalog again.
        let changes = &self.changes;
        changes.apply(&mut self.pager, &self.catalog, newest.as_ref())?;
        // An index that was created still has to be built.
        let keep_claims = self.catalog.created_index().is_some();
        self.pager.commit_part(keep_claims)?;
        match newest {
            Some(newest) => self.catalog = newest,
            None => self.catalog.commit(version),
        }
        self.changes.clear();
        Ok(())
    }

    fn rollback(&mut self) {
        self.pager.rollback();
        self.catalog.rollback();
        self.changes.clear();
    }

    /// Closes the database, and reports any problem in doing so. A transaction
    /// that is still open is rolled back.
    ///
    /// Dropping a `Database` closes it too, but ignores problems. No committed
    /// data is lost either way: what could not be finished is done the next
    /// time that the database is opened.
    pub fn close(mut self) -> Result<()> {
        self.pager.close()
    }
}
