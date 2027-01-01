use std::fmt;
use std::io;

pub type Result<T> = std::result::Result<T, Error>;

/// Everything that can go wrong while using a database.
#[derive(Debug)]
pub enum Error {
    /// The operating system reported a failure.
    Io(io::Error),
    /// The operating system reported a failure at the very end of a commit, so
    /// the changes may have been saved or not. Reopen the database to find out.
    Uncertain(io::Error),
    /// Another version of TradewindDB, which can't share it with this one, has
    /// the file open.
    Locked,
    /// Something else has the database open, in this program or another one, and the
    /// request needs it alone.
    InUse,
    /// Another transaction changed the same row or one with the same key,
    /// created or dropped something with the same name, or created an index
    /// that a row doesn't fit, so this one was undone. It has to be run again
    /// from its `BEGIN`.
    Conflict(String),
    /// Other transactions had the rows, keys or names that this one needed for
    /// longer than it was to wait, so it was undone.
    Timeout,
    /// The file is not a database, or its contents are damaged.
    Corrupt(String),
    /// The SQL text could not be parsed. Line and column count from 1.
    Syntax {
        message: String,
        line: usize,
        column: usize,
    },
    /// The SQL is well formed but refers to something that does not fit the
    /// schema, such as an unknown table.
    Semantic(String),
    /// A value or expression has the wrong type.
    Type(String),
    /// A calculation has no result, such as a division by zero or a number that
    /// is too large.
    Arithmetic(String),
    /// A row breaks a rule of its table, such as `NOT NULL` or `UNIQUE`.
    Constraint(String),
    /// An earlier error aborted the transaction, and undid its changes.
    /// Nothing but `ROLLBACK` is accepted until then.
    Aborted,
    /// [`Interrupter::interrupt`](crate::Interrupter::interrupt) was called, so
    /// the statement was undone.
    Interrupted,
    /// The request exceeds a limit of the engine.
    Limit(String),
}

impl Error {
    pub(crate) fn corrupt(message: impl Into<String>) -> Self {
        Error::Corrupt(message.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Uncertain(e) => write!(
                f,
                "I/O error: {e}; the changes may have been saved or not, \
                 so reopen the database and check"
            ),
            Error::Locked => write!(
                f,
                "the database is open in another version of TradewindDB, which can't share it"
            ),
            Error::InUse => write!(
                f,
                "the database is open somewhere else, which has to be closed for this"
            ),
            Error::Conflict(m) => write!(f, "{m}; run the transaction again"),
            Error::Timeout => write!(
                f,
                "another transaction is using the same row, key or name, and didn't end in time"
            ),
            Error::Corrupt(m) => write!(f, "invalid database file: {m}"),
            Error::Syntax {
                message,
                line,
                column,
            } => write!(f, "syntax error at line {line}, column {column}: {message}"),
            Error::Semantic(m) => write!(f, "{m}"),
            Error::Type(m) => write!(f, "type error: {m}"),
            Error::Arithmetic(m) => write!(f, "{m}"),
            Error::Constraint(m) => write!(f, "constraint violated: {m}"),
            Error::Aborted => write!(
                f,
                "an earlier error aborted the transaction; use ROLLBACK to end it"
            ),
            Error::Interrupted => write!(f, "the statement was interrupted"),
            Error::Limit(m) => write!(f, "limit exceeded: {m}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) | Error::Uncertain(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}
