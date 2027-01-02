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
//!
//! [`Database`] is where to start. [`Options`] opens one with other settings, [`Prepared`] is a
//! statement that runs often, and [`Interrupter`] stops one that takes too long.
//!
//! The [guide](https://github.com/TimMurphy/TradewindDB/blob/main/docs/guide.md) shows how to use
//! all of it, and the [SQL reference](https://github.com/TimMurphy/TradewindDB/blob/main/docs/sql.md)
//! has every statement.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod actions;
mod build;
mod catalog;
mod changes;
mod check;
mod combine;
mod decimal;
mod dump;
mod error;
mod exec;
mod expr;
mod foreign;
mod group;
mod hash;
mod identity;
mod interrupt;
mod join;
mod lookup;
mod nested;
mod number;
mod options;
mod order;
mod parallel;
mod prepared;
mod query;
mod rows;
mod rules;
mod runs;
mod scope;
mod sql;
mod storage;
#[cfg(test)]
mod testing;
mod time;
mod value;
mod views;

use std::ffi::OsString;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::Duration;

pub use check::Problem;
pub use decimal::Decimal;
pub use error::{Error, Result};
pub use exec::QueryResult;
pub use interrupt::Interrupter;
pub use options::Options;
pub use prepared::{Prepared, Sql};
pub use rows::{Column, Row, Rows};
pub use time::{Date, Timestamp};
pub use value::{DataType, Digits, FromValue, Value};

use build::Progress;
use catalog::Catalog;
use changes::Changes;
use query::{Query, Source, Step};
use sql::ast::{Command, Statement};
#[cfg(test)]
use storage::disk::Disk;
use storage::pager::Pager;

/// How long to wait for other transactions, unless a program changes it.
const WAIT_LIMIT: Duration = Duration::from_secs(10);

/// How often [`Database::transaction`] runs a transaction that conflicts.
const ATTEMPTS: u32 = 100;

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
    read_only: bool,
    /// Whether the transaction belongs to a closure, which can't end it.
    in_closure: bool,
    /// Whether statements are part of something that an interruption stops as a
    /// whole, even if it comes between two of them.
    in_sequence: bool,
    /// Whether a conflict has undone the last transaction.
    conflicted: bool,
    wait_limit: Option<Duration>,
    /// The most rows that a commit adds to an index that is being built.
    build_rows: usize,
    /// The most rows in a table to which an index is added without sorting them all.
    unsorted_rows: usize,
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("Database");
        debug.field("in_transaction", &self.in_transaction());
        debug
            .field("read_only", &self.read_only)
            .finish_non_exhaustive()
    }
}

/// A table, as [`Database::tables`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TableInfo {
    /// As statements find it, without quotes.
    pub name: String,
    /// A statement that creates the same table, with its keys but without the
    /// indexes below. It doesn't have to be the one that was used.
    pub sql: String,
    /// The indexes made with `CREATE INDEX`.
    pub indexes: Vec<IndexInfo>,
}

/// An index, as [`Database::tables`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexInfo {
    /// As statements find it, without quotes.
    pub name: String,
    /// A statement that creates the same index.
    pub sql: String,
}

/// A view, as [`Database::views`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ViewInfo {
    /// As statements find it, without quotes.
    pub name: String,
    /// A statement that creates the same view. It can differ from the one that was used
    /// if something has been renamed since.
    pub sql: String,
}

/// What [`Database::query`] has started.
enum Started {
    Query(Query),
    /// The columns and rows of a statement that is done.
    Done(Vec<String>, Vec<Vec<Value>>),
}

/// Statements that are run as one: a script, or a transaction with a closure.
/// They end when this is dropped, which also happens after a panic.
struct Sequence<'db> {
    db: &'db mut Database,
    /// What `in_closure` and `in_sequence` were before, because a closure can run
    /// a script.
    before: (bool, bool),
    /// Whether this has begun a transaction, which has to end along with it.
    has_begun: bool,
}

impl Sequence<'_> {
    fn new(db: &mut Database) -> Sequence<'_> {
        let before = (db.in_closure, db.in_sequence);
        if !db.in_sequence {
            db.pager.interrupter().clear();
        }
        db.in_sequence = true;
        Sequence {
            db,
            before,
            has_begun: false,
        }
    }

    /// Undoes the transaction, unless it has been committed.
    fn undo(&mut self) {
        if std::mem::take(&mut self.has_begun) && self.db.in_transaction() {
            self.db.rollback();
            self.db.transaction = Transaction::None;
        }
    }
}

impl Drop for Sequence<'_> {
    fn drop(&mut self) {
        self.undo();
        (self.db.in_closure, self.db.in_sequence) = self.before;
    }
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
        Options::new().open(path)
    }

    #[cfg(test)]
    fn open_on(disk: Box<dyn Disk>) -> Result<Database> {
        Options::new().open_on(disk)
    }

    fn on(mut pager: Pager, read_only: bool) -> Result<Database> {
        if read_only && pager.catalog_root() == 0 {
            return Err(Error::corrupt("there is no database in this file"));
        }
        pager.begin()?;
        let catalog = Catalog::load(&mut pager)?;
        pager.end();
        let mut db = Database {
            pager,
            catalog,
            changes: Changes::default(),
            transaction: Transaction::None,
            reading: false,
            read_only,
            in_closure: false,
            in_sequence: false,
            conflicted: false,
            wait_limit: Some(WAIT_LIMIT),
            build_rows: usize::MAX,
            unsorted_rows: build::ROWS,
        };
        if !read_only {
            db.remove_abandoned_indexes();
        }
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
    /// This can also run an `INSERT`, `UPDATE` or `DELETE` that has `RETURNING`.
    /// When this returns, that is done, whether or not its rows are then read.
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
        match self.start_query(&|| sql.command(values)) {
            Ok(Started::Query(query)) => Ok(Rows::new(self, query.columns, query.step)),
            Ok(Started::Done(columns, rows)) => Ok(Rows::of_list(self, columns, rows)),
            Err(e) => {
                self.undo(&e);
                Err(e)
            }
        }
    }

    fn start_query(&mut self, command: &dyn Fn() -> Result<Command>) -> Result<Started> {
        self.pager.interrupter().check()?;
        let select = match command()? {
            Command::Statement(Statement::Select(select)) => select,
            first => {
                if prepared::has_rows(&first)
                    && let QueryResult::Rows { columns, rows } = self.run(first, command)?
                {
                    return Ok(Started::Done(columns, rows));
                }
                return Err(Error::Semantic(
                    "this statement has no rows to read, so use execute for it".into(),
                ));
            }
        };
        if self.transaction == Transaction::None {
            self.begin()?;
        }
        let select = prepared::insert_views(Statement::Select(select), &self.catalog)?;
        let Statement::Select(select) = select else {
            unreachable!("it stays what it is");
        };
        let mut source = Source {
            pager: &mut self.pager,
            changes: &self.changes,
            catalog: &self.catalog,
            is_sample: false,
        };
        let query = query::plan(&mut source, *select)?;
        self.reading = true;
        Ok(Started::Query(query))
    }

    /// The next row of the query that is being read.
    fn next_row(&mut self, step: &mut dyn Step) -> Result<Option<Vec<Value>>> {
        self.pager.interrupter().check()?;
        step.next(&mut Source {
            pager: &mut self.pager,
            changes: &self.changes,
            catalog: &self.catalog,
            is_sample: false,
        })
    }

    /// Ends the query that is being read.
    fn end_query(&mut self, error: Option<&Error>) {
        self.reading = false;
        if let Some(e) = error {
            self.undo(e);
        } else if self.transaction == Transaction::None {
            self.pager.end();
        } else {
            self.pager.remove_temporary();
        }
    }

    /// Runs any number of SQL statements, which have semicolons between them, and
    /// stops at the first error. What `SELECT` and `RETURNING` give is dropped.
    ///
    /// If there is a syntax error anywhere, nothing is run at all. After any
    /// other error, the statements before it stay done, unless they are part of
    /// the same transaction. One that the script starts and doesn't end stays
    /// open, also after an error: [`in_transaction`](Database::in_transaction)
    /// says so.
    pub fn execute_script(&mut self, sql: &str) -> Result<()> {
        let commands = match sql::parse_script(sql) {
            Ok(commands) => commands,
            // Like with a single statement, this aborts an open transaction.
            Err(e) => {
                self.prepare_to_run()?;
                if self.transaction == Transaction::Aborted {
                    return Err(Error::Aborted);
                }
                self.undo(&e);
                return Err(e);
            }
        };
        let sequence = Sequence::new(self);
        commands.into_iter().try_for_each(|(command, part)| {
            let first = std::cell::Cell::new(Some(command));
            let result = sequence.db.execute_command(&|| {
                let command = match first.take() {
                    Some(command) => command,
                    None => sql::parse(&sql[part.clone()])?.0,
                };
                prepared::insert_time(command, &[])
            });
            result.map(|_| ())
        })
    }

    /// Runs a closure in a transaction, and commits what it did if it returns
    /// `Ok`. If it returns an error or panics, its changes are undone.
    ///
    /// After a [`Conflict`](Error::Conflict) with another transaction, this runs
    /// the closure again, up to 100 times. So it must not rely on anything that
    /// it did in the database or elsewhere before. Do what can't be undone after
    /// this has returned.
    ///
    /// The closure can't end the transaction itself, or start another.
    ///
    /// ```
    /// use tradewinddb::{Database, Error};
    ///
    /// # let path = std::env::temp_dir().join(format!("tradewind-doc-closure-{}.tradewind", std::process::id()));
    /// # let _ = std::fs::remove_file(&path);
    /// # let mut db = Database::open(&path)?;
    /// # db.execute("CREATE TABLE ports (name TEXT NOT NULL, ships INTEGER NOT NULL)")?;
    /// # db.execute("INSERT INTO ports VALUES ('Lisbon', 3), ('Macau', 4)")?;
    /// db.transaction(|db| {
    ///     db.execute("UPDATE ports SET ships = ships - 1 WHERE name = 'Lisbon'")?;
    ///     db.execute("UPDATE ports SET ships = ships + 1 WHERE name = 'Macau'")?;
    ///     Ok::<_, Error>(())
    /// })?;
    /// # drop(db);
    /// # std::fs::remove_file(&path)?;
    /// # Ok::<(), tradewinddb::Error>(())
    /// ```
    pub fn transaction<T, E: From<Error>>(
        &mut self,
        mut action: impl FnMut(&mut Database) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let mut sequence = Sequence::new(self);
        let mut attempt = 1;
        loop {
            sequence.db.execute("BEGIN")?;
            sequence.has_begun = true;
            sequence.db.in_closure = true;
            let result = action(sequence.db);
            sequence.db.in_closure = false;
            let result = match result {
                Ok(value) => {
                    let result = sequence.db.execute("COMMIT");
                    result.map(|_| value).map_err(E::from)
                }
                Err(e) => Err(e),
            };
            // The closure may have turned the conflict into something else.
            if result.is_ok() || !sequence.db.conflicted || attempt == ATTEMPTS {
                return result;
            }
            sequence.undo();
            attempt += 1;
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
            self.end_query(None);
        }
        if !self.in_sequence {
            self.pager.interrupter().clear();
        }
        self.pager.check_usable()
    }

    /// Undoes what a statement has done that failed.
    fn undo(&mut self, error: &Error) {
        self.rollback();
        if self.transaction == Transaction::Open {
            self.transaction = Transaction::Aborted;
            self.conflicted = matches!(error, Error::Conflict(_));
        }
    }

    /// Runs what `command` returns, which is called again if it has to run again.
    fn execute_command(&mut self, command: &dyn Fn() -> Result<Command>) -> Result<QueryResult> {
        self.prepare_to_run()?;
        if self.transaction == Transaction::Aborted {
            if self.in_closure || !matches!(command(), Ok(Command::Rollback)) {
                return Err(Error::Aborted);
            }
            self.transaction = Transaction::None;
            return Ok(QueryResult::RolledBack);
        }

        // Between the statements of a sequence, there can have been one.
        let result = self.pager.interrupter().check();
        let result = result.and_then(|()| self.run(command()?, command));
        if let Err(e) = &result {
            self.undo(e);
        }
        result
    }

    /// The tables and their indexes as the next statement would see them, in the
    /// order of their names. Indexes that are still being built aren't included.
    pub fn tables(&mut self) -> Result<Vec<TableInfo>> {
        self.refresh_catalog()?;
        let tables = self.catalog.tables().map(|table| {
            let indexes = table.indexes.iter().filter(|index| index.is_usable());
            let indexes = indexes.filter_map(|index| {
                Some(IndexInfo {
                    name: index.name.clone()?,
                    sql: table.index_sql(index)?,
                })
            });
            let mut indexes: Vec<_> = indexes.collect();
            indexes.sort_by(|a, b| a.name.cmp(&b.name));
            TableInfo {
                name: table.name.clone(),
                sql: table.sql(&self.catalog),
                indexes,
            }
        });
        let mut tables: Vec<_> = tables.collect();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(tables)
    }

    /// The views as the next statement would see them. Each one comes after those that
    /// it uses itself.
    pub fn views(&mut self) -> Result<Vec<ViewInfo>> {
        self.refresh_catalog()?;
        let views = self.catalog.views().into_iter().map(|view| ViewInfo {
            name: view.name.clone(),
            sql: view.sql(&self.catalog),
        });
        Ok(views.collect())
    }

    /// Makes the catalog what the next statement would see.
    fn refresh_catalog(&mut self) -> Result<()> {
        self.prepare_to_run()?;
        match self.transaction {
            Transaction::None => {
                let result = self.begin();
                self.pager.end();
                result
            }
            Transaction::Open => Ok(()),
            Transaction::Aborted => Err(Error::Aborted),
        }
    }

    /// Whether a transaction has been started and not ended. One that was
    /// aborted by an error counts until `ROLLBACK`.
    pub fn in_transaction(&self) -> bool {
        self.transaction != Transaction::None
    }

    /// Runs a command, which `again` returns if it is needed once more. If it
    /// fails, the caller rolls back.
    fn run(
        &mut self,
        command: Command,
        again: &dyn Fn() -> Result<Command>,
    ) -> Result<QueryResult> {
        let open = self.transaction == Transaction::Open;
        self.pager.set_wait(self.wait_limit);
        match command {
            Command::Commit | Command::Rollback if self.in_closure => Err(Error::Semantic(
                "this transaction ends when the closure returns".into(),
            )),
            Command::Statement(statement) if self.read_only && !statement.is_query() => {
                Err(Error::ReadOnly)
            }
            Command::Begin if open => Err(Error::Semantic("a transaction is already open".into())),
            Command::Begin => {
                self.begin()?;
                self.transaction = Transaction::Open;
                self.conflicted = false;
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
            Command::Statement(Statement::Reindex { .. }) if open => Err(Error::Semantic(
                "REINDEX can't be part of a transaction".into(),
            )),
            Command::Statement(Statement::Reindex { name, is_table }) => {
                self.rebuild_indexes(&name, is_table)
            }
            Command::Statement(statement) if open => self.run_statement(statement),
            Command::Statement(statement) => self.run_alone(statement, again),
            Command::Timed(_) => unreachable!("the time has been inserted"),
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
        again: &dyn Fn() -> Result<Command>,
    ) -> Result<QueryResult> {
        // It is tried once in the way that is faster for a statement that changes little.
        // A query in it could take long without reading many pages.
        let mut alone = statement.changes_rows_without_query();
        loop {
            match std::mem::take(&mut alone) {
                true => self.begin_alone()?,
                false => self.begin()?,
            }
            let result = self.run_statement(statement);
            let is_settled = match &result {
                _ if !self.pager.is_alone() => true,
                // It turned out to be large.
                Err(Error::Conflict(_)) => false,
                // If it found nothing to change, or failed, that may be because of what an
                // open transaction is about to change. Then it waits for that one. Or
                // because of a commit that a power failure could still undo, which it
                // mustn't tell anybody about.
                Err(_) => {
                    !self.pager.sees_unsynced() && self.pager.claims_are_free().unwrap_or(true)
                }
                Ok(_) if self.changes.is_empty() => {
                    !self.pager.sees_unsynced() && self.pager.claims_are_free()?
                }
                Ok(_) => true,
            };
            match result {
                _ if !is_settled => self.rollback(),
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
            let Command::Statement(again) = again()? else {
                unreachable!("this was a statement before");
            };
            statement = again;
        }
    }

    /// Builds an index again, or all those of a table, one after the other.
    fn rebuild_indexes(&mut self, name: &str, is_table: bool) -> Result<QueryResult> {
        self.begin()?;
        let numbers: Vec<_> = if is_table {
            let indexes = self.catalog.table(name)?.indexes.iter();
            let usable = indexes.filter(|index| index.is_usable());
            usable.map(|index| index.number).collect()
        } else {
            let index = self.catalog.index(name).map(|(_, index)| index);
            let index = index
                .filter(|index| index.is_usable())
                .ok_or_else(|| Error::Semantic(format!("there is no index '{name}'")))?;
            vec![index.number]
        };
        self.pager.end();
        let mut failed = None;
        for number in numbers {
            self.pager.set_wait(self.wait_limit);
            let result = self.run_alone(Statement::Rebuild(number), &|| {
                Ok(Command::Statement(Statement::Rebuild(number)))
            });
            match result {
                Ok(_) => {}
                // The others can still be repaired.
                Err(e @ (Error::Constraint(_) | Error::Limit(_) | Error::Corrupt(_))) => {
                    self.rollback();
                    failed.get_or_insert(e);
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        Ok(QueryResult::Reindexed)
    }

    /// Goes through the whole database as it is at the moment, and returns what is
    /// damaged. Others can go on using it. This reads every page, and compares
    /// indexes with their tables, so it takes a while in a large database. It
    /// describes at most 100 problems.
    ///
    /// `REINDEX` builds a damaged index again. What else is damaged can't be repaired,
    /// but the rest can still be read.
    pub fn check(&mut self) -> Result<Vec<Problem>> {
        self.prepare_outside("a database can't be checked in a transaction")?;
        let result = self.begin();
        let result = result.and_then(|()| check::check(&mut self.pager, &self.catalog));
        self.pager.end();
        result
    }

    /// Copies the database as it is at the moment to a new file, which must not exist.
    /// Others can go on using it. The copy is a database like any other. On Unix, it gets
    /// the same owner, group and permissions, if possible, but no access control list.
    ///
    /// If this fails, it removes the file again. If the program is killed before this
    /// returns, a part of the file can be left, which can't be opened.
    pub fn back_up(&mut self, path: impl AsRef<Path>) -> Result<()> {
        self.prepare_outside("a database can't be copied in a transaction")?;
        let path = path.as_ref();
        let file = create_copy(path)?;
        self.pager.share(&file);
        let result = self.begin().and_then(|()| {
            let mut writer = BufWriter::with_capacity(1 << 20, &file);
            self.pager.back_up(&mut writer)?;
            writer.flush()?;
            file.sync_all()?;
            Ok(sync_directory_of(path)?)
        });
        self.pager.end();
        // Closed first, because Windows can't always remove an open file.
        drop(file);
        if result.is_err() {
            let _ = std::fs::remove_file(path);
        }
        result
    }

    /// Writes the database as it is at the moment as SQL statements, which make the same
    /// one in an empty database. Others can go on using it.
    ///
    /// If it is damaged, this writes as much as can be read, and returns what is wrong with
    /// the rest. That is added to the end of the statements as comments, too.
    pub fn dump(&mut self, mut output: impl Write) -> Result<Vec<Problem>> {
        self.prepare_outside("a database can't be dumped in a transaction")?;
        let result = self.begin();
        let result = result
            .and_then(|()| dump::dump(&mut self.pager, &self.catalog, &mut output))
            .and_then(|problems| Ok(output.flush().map(|()| problems)?));
        self.pager.end();
        result
    }

    /// Writes the database again without the space that isn't used any more, and with
    /// its trees in order. This takes as much free space as the database needs then.
    /// Nothing else can have the database open, or this fails with [`Error::InUse`].
    /// Until it is done, nothing else can open it. If the file has an access control list,
    /// that is lost.
    ///
    /// If this fails or is interrupted, the database stays as it was. That is also so if
    /// it is damaged.
    pub fn compact(&mut self) -> Result<()> {
        self.prepare_outside("a database can't be compacted in a transaction")?;
        if self.read_only {
            return Err(Error::ReadOnly);
        }
        self.pager.compact(|pager| {
            let catalog = Catalog::load(pager)?;
            catalog::copy(pager, &catalog)
        })
    }

    /// Comes before what isn't a statement, and can't be part of a transaction. Fails with
    /// `message` if there is one.
    fn prepare_outside(&mut self, message: &str) -> Result<()> {
        self.prepare_to_run()?;
        match self.transaction {
            Transaction::None => Ok(()),
            Transaction::Open => Err(Error::Semantic(message.into())),
            Transaction::Aborted => Err(Error::Aborted),
        }
    }

    /// Adds all rows of its table to an index that has just been created, and
    /// whose name is still claimed.
    fn build(&mut self, name: &str) -> Result<()> {
        let mut progress = None;
        loop {
            // The first part only reads.
            let has_committed = progress.is_some();
            match self.build_part(name, &mut progress) {
                Ok(true) => return Ok(()),
                Ok(false) if has_committed => self.pager.pause(build::PAUSE),
                Ok(false) => {}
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

    /// Begins a build, or makes one commit of it. Returns whether it was the last.
    fn build_part(&mut self, name: &str, progress: &mut Option<Progress>) -> Result<bool> {
        // The table may have got its first large values since the last step.
        self.begin()?;
        let Some((table, index)) = self.catalog.index(name) else {
            return Err(Error::corrupt("an index has gone missing"));
        };
        let Some(progress) = progress else {
            let progress = progress.insert(Progress::new(self.build_rows));
            progress.sort(&mut self.pager, table, index, self.unsorted_rows)?;
            self.pager.end_snapshot();
            return Ok(false);
        };
        self.pager.start_writing()?;
        let step = progress.step(&mut self.pager, table, index)?;
        self.pager
            .commit_part(matches!(step, build::Step::Partial))?;
        progress.adapt(self.pager.commit_time());
        match step {
            build::Step::Partial => Ok(false),
            build::Step::Finished => Ok(true),
            build::Step::Removed(e) => Err(e),
        }
    }

    #[cfg(test)]
    fn build_step(&mut self, name: &str) -> Result<bool> {
        self.build_part(name, &mut Some(Progress::new(self.build_rows)))
    }

    /// Takes a snapshot of the database as it is now.
    fn begin(&mut self) -> Result<()> {
        self.pager.begin()?;
        if !self.catalog.is_current(&self.pager) {
            self.catalog = Catalog::load(&mut self.pager)?;
        }
        Ok(())
    }

    /// The same for a statement that changes rows, as [`Pager::begin_alone`] says.
    fn begin_alone(&mut self) -> Result<()> {
        self.pager.begin_alone()?;
        if !self.catalog.is_current(&self.pager) {
            // Reading the definitions can take long, so others aren't kept from
            // committing meanwhile.
            self.pager.end();
            return self.begin();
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
        let mut newest = match self.catalog.is_current(&self.pager) {
            true => None,
            false => Some(Catalog::load(&mut self.pager)?),
        };
        if let Some(newest) = &newest
            && let mut tables = self.changes.tables()
            && !tables.all(|table| self.catalog.is_unaltered(table, newest))
        {
            return Err(catalog::table_has_changed());
        }
        if self.pager.is_outdated() {
            let (pager, changes) = (&mut self.pager, &mut self.changes);
            rules::check_new(pager, changes, &self.catalog, newest.as_ref())?;
        }
        if self.catalog.has_changes() {
            self.catalog.apply(&mut self.pager, newest.as_ref())?;
            if newest.is_some() {
                // This also has what was just applied.
                newest = Some(Catalog::load(&mut self.pager)?);
            }
        }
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

/// Creates the file for a backup. On Unix, only its owner can use it at first.
fn create_copy(path: &Path) -> io::Result<File> {
    for ending in ["-log", "-log2"] {
        let mut log = OsString::from(path);
        log.push(ending);
        if Path::new(&log).try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is there already, and would be taken for a log of the copy",
                    Path::new(&log).display()
                ),
            ));
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Makes sure that a new file in the directory survives a power failure.
fn sync_directory_of(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let directory = match path.parent() {
            Some(parent) if parent != Path::new("") => parent,
            _ => Path::new("."),
        };
        match File::open(directory)?.sync_all() {
            // Some file systems have no such operation.
            Err(e)
                if !matches!(
                    e.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
                ) =>
            {
                return Err(e);
            }
            _ => {}
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}
