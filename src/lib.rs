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

mod catalog;
mod changes;
#[cfg(test)]
mod crash_tests;
mod error;
mod exec;
mod expr;
#[cfg(test)]
mod interleave;
#[cfg(test)]
mod program_tests;
#[cfg(test)]
mod sim_disk;
mod sql;
mod storage;
#[cfg(test)]
mod test_util;
mod value;

use std::path::Path;
use std::time::Duration;

pub use error::{Error, Result};
pub use exec::QueryResult;
pub use value::{DataType, Value};

use catalog::Catalog;
use changes::Changes;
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
/// changes. They only get in each other's way if they change the same row, or
/// create tables with the same name. Then the second waits until the first has
/// ended, and if that was committed, fails with [`Error::Conflict`].
pub struct Database {
    pager: Pager,
    catalog: Catalog,
    /// What the current transaction has changed.
    changes: Changes,
    transaction: Transaction,
    wait_limit: Option<Duration>,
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
        Ok(Database {
            pager,
            catalog,
            changes: Changes::default(),
            transaction: Transaction::None,
            wait_limit: Some(WAIT_LIMIT),
        })
    }

    /// Sets how long a statement may wait for other transactions that have
    /// changed the same rows, before it fails with [`Error::Timeout`]. `None`
    /// is for as long as it takes. It is 10 seconds unless this is called.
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
    /// A transaction that fails with [`Error::Conflict`] has to be run again.
    /// This does that by itself for a statement outside a transaction.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        self.pager.check_usable()?;
        if self.transaction == Transaction::Aborted {
            let Ok(Command::Rollback) = sql::parse(sql) else {
                return Err(Error::Aborted);
            };
            self.transaction = Transaction::None;
            return Ok(QueryResult::RolledBack);
        }

        let result = self.run(sql);
        if result.is_err() {
            self.rollback();
            if self.transaction == Transaction::Open {
                self.transaction = Transaction::Aborted;
            }
        }
        result
    }

    /// Whether a transaction has been started and not ended. One that was
    /// aborted by an error counts until `ROLLBACK`.
    pub fn in_transaction(&self) -> bool {
        self.transaction != Transaction::None
    }

    /// Runs a statement. If it fails, the caller rolls back.
    fn run(&mut self, sql: &str) -> Result<QueryResult> {
        let open = self.transaction == Transaction::Open;
        let command = sql::parse(sql)?;
        self.pager.set_wait(self.wait_limit);
        match command {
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
            Command::Statement(statement) if open => self.run_statement(statement),
            Command::Statement(statement) => self.run_alone(statement),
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
    fn run_alone(&mut self, statement: Statement) -> Result<QueryResult> {
        // Others never conflict, and an `INSERT` can be large.
        let can_conflict = !matches!(
            statement,
            Statement::Insert { .. } | Statement::Select { .. }
        );
        let copy = can_conflict.then(|| statement.clone());
        let mut next = Some(statement);
        while let Some(statement) = next {
            self.begin()?;
            match self.run_statement(statement) {
                Err(Error::Conflict(_)) => {
                    // The rows stay claimed. Otherwise a statement that
                    // changes many could conflict again every time.
                    self.pager.end_snapshot();
                    self.catalog.rollback();
                    self.changes.clear();
                }
                result => {
                    let result = result?;
                    self.commit()?;
                    self.pager.end();
                    return Ok(result);
                }
            }
            // If it has the rows, nobody is left to wait for. Otherwise it gave
            // them up because of a circle.
            if !self.pager.has_claims() && self.pager.waited_too_long() {
                break;
            }
            next = copy.clone();
        }
        Err(Error::Timeout)
    }

    /// Takes a snapshot of the database as it is now.
    fn begin(&mut self) -> Result<()> {
        self.pager.begin()?;
        if !self.catalog.is_current(&self.pager) {
            self.catalog = Catalog::load(&mut self.pager)?;
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<()> {
        if self.changes.is_empty() && !self.catalog.has_changes() {
            return Ok(());
        }
        self.pager.start_writing()?;
        let knows_all = self.catalog.is_current(&self.pager);
        let roots = self.catalog.apply(&mut self.pager)?;
        self.changes.apply(&mut self.pager, &roots)?;
        let version = knows_all.then(|| self.pager.schema_version());
        self.pager.commit()?;
        self.catalog.commit(&roots, version);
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
