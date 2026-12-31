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
use storage::disk::RealDisk;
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
    /// Opens a database file, creating it if it doesn't exist.
    pub fn open(path: impl AsRef<Path>) -> Result<Database> {
        let mut pager = Pager::open(Box::new(RealDisk::open(path.as_ref())?))?;
        let catalog = Catalog::load(&mut pager)?;
        Ok(Database { pager, catalog })
    }

    /// Runs one SQL statement, which may end with a semicolon.
    ///
    /// When this returns `Ok`, any changes are on disk. If the statement
    /// fails, it changes nothing. The exception is a failure while writing to
    /// the file: then every later call fails until the database is reopened,
    /// and the file may be damaged. Running out of space to grow the file is
    /// safe: the file keeps the data it had.
    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        self.pager.check_usable()?;
        let statement = sql::parse(sql)?;
        match exec::execute(&mut self.pager, &mut self.catalog, statement) {
            Ok(result) => {
                self.pager.commit()?;
                Ok(result)
            }
            Err(e) => {
                self.pager.rollback();
                Err(e)
            }
        }
    }
}
