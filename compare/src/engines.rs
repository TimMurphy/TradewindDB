//! The three engines behind one interface, with settings that are as alike as they can be.

use std::path::{Path, PathBuf};
use std::time::Duration;

use postgres::fallible_iterator::FallibleIterator;
use postgres::types::{ToSql, Type};
use postgres::{Client, NoTls};
use rusqlite::types::{Assign, ValueRef};
use tradewinddb::{Options, Prepared, QueryResult, Value};

use crate::Result;

/// How much of the data each engine may keep in memory. In TradewindDB and SQLite, that is
/// for each session, and in PostgreSQL for all together.
pub const CACHE_MIB: usize = 64;
/// How much a step of a query may use before it needs a temporary file.
pub const STATEMENT_MIB: usize = 16;

/// An engine with an empty database, which is removed when this is dropped.
pub trait Engine {
    fn connect(&self) -> Result<Box<dyn Session>>;
}

/// One connection to a database.
pub trait Session: Send {
    /// Runs a statement once for each list of values, and prepares it only once. Outside a
    /// transaction, each time is a commit. In the SQL, `$1` is the first value, and
    /// `BIGINT` a whole number with 64 bits.
    ///
    /// Returns a number that is the same if the results are, in the same order.
    fn run(&mut self, sql: &str, values: &[Vec<Value>]) -> Result<u64>;
}

/// Adds up results, so that they can be compared, and so that each engine has to hand over
/// all of them.
struct Digest(u64);

impl Digest {
    fn new() -> Digest {
        Digest(0xCBF2_9CE4_8422_2325)
    }

    fn number(&mut self, number: u64) {
        self.0 = (self.0 ^ number)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(29);
    }

    fn integer(&mut self, integer: i64) {
        self.number(integer.cast_unsigned());
    }

    fn text(&mut self, text: &[u8]) {
        self.number(text.len() as u64);
        for part in text.chunks(8) {
            let mut bytes = [0; 8];
            bytes[..part.len()].copy_from_slice(part);
            self.number(u64::from_le_bytes(bytes));
        }
    }
}

fn unexpected(what: impl std::fmt::Debug) -> crate::Error {
    format!("a result has an unexpected value: {what:?}").into()
}

// TradewindDB

pub struct Tradewind {
    path: PathBuf,
    /// Whether a commit waits until the disk has it.
    waits: bool,
}

impl Tradewind {
    pub fn new(directory: &Path, waits: bool) -> Tradewind {
        Tradewind {
            path: directory.join("speed.tradewind"),
            waits,
        }
    }
}

impl Engine for Tradewind {
    fn connect(&self) -> Result<Box<dyn Session>> {
        let options = Options::new()
            .cache_size(CACHE_MIB << 20)
            .statement_memory(STATEMENT_MIB << 20)
            .wait_for_disk(self.waits);
        Ok(Box::new(options.open(&self.path)?))
    }
}

impl Session for tradewinddb::Database {
    fn run(&mut self, sql: &str, values: &[Vec<Value>]) -> Result<u64> {
        let sql = sql.replace('$', "?").replace("BIGINT", "INTEGER");
        let statement = Prepared::new(&sql)?;
        let mut digest = Digest::new();
        for values in values {
            if statement.has_rows() {
                for row in self.query(&statement, values)? {
                    for value in row?.values() {
                        match value {
                            Value::Integer(integer) => digest.integer(*integer),
                            Value::Text(text) => digest.text(text.as_bytes()),
                            other => return Err(unexpected(other)),
                        }
                    }
                }
            } else {
                digest.number(match self.execute_with(&statement, values)? {
                    QueryResult::Inserted(rows)
                    | QueryResult::Updated(rows)
                    | QueryResult::Deleted(rows) => rows,
                    _ => 0,
                });
            }
        }
        Ok(digest.0)
    }
}

// SQLite

pub struct Sqlite {
    path: PathBuf,
    /// Whether a commit waits until the disk has it.
    waits: bool,
}

impl Sqlite {
    pub fn new(directory: &Path, waits: bool) -> Sqlite {
        Sqlite {
            path: directory.join("speed.sqlite"),
            waits,
        }
    }
}

impl Engine for Sqlite {
    fn connect(&self) -> Result<Box<dyn Session>> {
        let connection = rusqlite::Connection::open(&self.path)?;
        connection.busy_timeout(Duration::from_secs(60))?;
        // With a log, and a sync for each commit, as in the other two. Without
        // `fullfsync`, a commit on macOS doesn't wait until the disk has it.
        let syncs = match self.waits {
            true => {
                "PRAGMA synchronous = FULL; PRAGMA fullfsync = ON; PRAGMA checkpoint_fullfsync = ON;"
            }
            false => "PRAGMA synchronous = OFF;",
        };
        connection.execute_batch(&format!(
            "PRAGMA journal_mode = WAL; {syncs} PRAGMA cache_size = -{};",
            CACHE_MIB << 10
        ))?;
        Ok(Box::new(connection))
    }
}

/// Lends a value to SQLite without copying it.
struct ForSqlite<'a>(&'a Value);

impl rusqlite::ToSql for ForSqlite<'_> {
    fn to_sql(&self, parameter: Assign<'_>) -> rusqlite::Result<()> {
        match self.0 {
            Value::Integer(integer) => rusqlite::ToSql::to_sql(integer, parameter),
            Value::Text(text) => rusqlite::ToSql::to_sql(text, parameter),
            other => unreachable!("no measurement uses {other:?}"),
        }
    }
}

impl Session for rusqlite::Connection {
    fn run(&mut self, sql: &str, values: &[Vec<Value>]) -> Result<u64> {
        let sql = sql.replace('$', "?").replace("BIGINT", "INTEGER");
        let mut statement = self.prepare(&sql)?;
        let columns = statement.column_count();
        // SQLite otherwise says how many rows the last such statement changed.
        let changes = ["INSERT", "UPDATE", "DELETE"]
            .iter()
            .any(|word| sql.starts_with(word));
        let mut digest = Digest::new();
        for values in values {
            let values = rusqlite::params_from_iter(values.iter().map(ForSqlite));
            if columns == 0 {
                let rows = statement.execute(values)?;
                digest.number(if changes { rows as u64 } else { 0 });
                continue;
            }
            let mut rows = statement.query(values)?;
            while let Some(row) = rows.next()? {
                for column in 0..columns {
                    match row.get_ref(column)? {
                        ValueRef::Integer(integer) => digest.integer(integer),
                        ValueRef::Text(text) => digest.text(text),
                        other => return Err(unexpected(other)),
                    }
                }
            }
        }
        Ok(digest.0)
    }
}

// PostgreSQL

pub struct Postgres {
    config: postgres::Config,
    schema: String,
}

impl Postgres {
    /// Makes a schema of its own, so that nothing else in the database is touched.
    pub fn new(config: &postgres::Config) -> Result<Postgres> {
        let schema = format!("tradewind_compare_{}", std::process::id());
        let mut client = config.connect(NoTls)?;
        client.batch_execute(&format!("CREATE SCHEMA {schema}"))?;
        Ok(Postgres {
            config: config.clone(),
            schema,
        })
    }
}

impl Drop for Postgres {
    fn drop(&mut self) {
        let dropped = self.config.connect(NoTls).and_then(|mut client| {
            client.batch_execute(&format!(
                "SET client_min_messages = warning; DROP SCHEMA {} CASCADE",
                self.schema
            ))
        });
        if let Err(error) = dropped {
            let schema = &self.schema;
            let error = crate::explain(&error);
            eprintln!("The schema {schema} is still in PostgreSQL: {error}");
        }
    }
}

impl Engine for Postgres {
    fn connect(&self) -> Result<Box<dyn Session>> {
        let mut client = self.config.connect(NoTls)?;
        client.batch_execute(&format!("SET search_path TO {}", self.schema))?;
        Ok(Box::new(client))
    }
}

impl Session for Client {
    fn run(&mut self, sql: &str, values: &[Vec<Value>]) -> Result<u64> {
        let statement = self.prepare(sql)?;
        let types: Vec<Type> = statement
            .columns()
            .iter()
            .map(|column| column.type_().clone())
            .collect();
        let mut digest = Digest::new();
        for values in values {
            let values = values.iter().map(|value| match value {
                Value::Integer(integer) => integer as &(dyn ToSql + Sync),
                Value::Text(text) => text,
                other => unreachable!("no measurement uses {other:?}"),
            });
            if types.is_empty() {
                let values: Vec<_> = values.collect();
                digest.number(self.execute(&statement, &values)?);
                continue;
            }
            let mut rows = self.query_raw(&statement, values)?;
            while let Some(row) = rows.next()? {
                for (column, kind) in types.iter().enumerate() {
                    match *kind {
                        Type::INT8 => digest.integer(row.try_get(column)?),
                        Type::TEXT => digest.text(row.try_get::<_, &str>(column)?.as_bytes()),
                        _ => return Err(unexpected(kind)),
                    }
                }
            }
        }
        Ok(digest.0)
    }
}
