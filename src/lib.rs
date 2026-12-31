//! TradewindDB: an embeddable SQL database engine written from scratch.
//!
//! ```
//! use tradewinddb::{Database, QueryResult, Value};
//!
//! # let path = std::env::temp_dir().join(format!("tradewind-doc-{}.db", std::process::id()));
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
#[cfg(test)]
mod crash_tests;
mod error;
mod exec;
mod expr;
#[cfg(test)]
mod sim_disk;
mod sql;
mod storage;
#[cfg(test)]
mod test_util;
mod value;

use std::path::Path;

pub use error::{Error, Result};
pub use exec::QueryResult;
pub use value::{DataType, Value};

use catalog::Catalog;
use storage::disk::{Disk, RealDisk};
use storage::pager::Pager;

/// An open database file.
///
/// The file is locked until this is dropped, so only one `Database` at a time
/// can have it open.
pub struct Database {
    pager: Pager,
    catalog: Catalog,
}

impl Database {
    /// Opens a database file, creating it if it doesn't exist. If the last
    /// program to use it crashed, this recovers all that was committed.
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        Database::open_on(Box::new(RealDisk::open(path.as_ref())?))
    }

    fn open_on(disk: Box<dyn Disk>) -> Result<Database> {
        let mut pager = Pager::open(disk)?;
        let catalog = Catalog::load(&mut pager)?;
        Ok(Database { pager, catalog })
    }

    /// Runs one SQL statement, which may end with a semicolon.
    ///
    /// When this returns `Ok`, any changes are durable: they survive a crash
    /// or a power failure. If the statement fails, it changes nothing. After
    /// some disk errors, every later call fails until the database is
    /// reopened, which recovers all that was committed.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        self.pager.check_usable()?;
        let statement = sql::parse(sql)?;
        let result = exec::execute(&mut self.pager, &mut self.catalog, statement)
            .and_then(|result| self.commit().map(|()| result));
        if result.is_err() {
            self.rollback();
        }
        result
    }

    fn commit(&mut self) -> Result<()> {
        self.pager.commit()?;
        self.catalog.commit();
        Ok(())
    }

    fn rollback(&mut self) {
        self.pager.rollback();
        self.catalog.rollback();
    }

    /// Closes the database, and reports any problem in doing so.
    ///
    /// Dropping a `Database` closes it too, but ignores problems. No committed
    /// data is lost either way: what could not be finished is done the next
    /// time that the database is opened.
    pub fn close(mut self) -> Result<()> {
        self.pager.close()
    }
}
