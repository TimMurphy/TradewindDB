//! The rows of a query, and getting Rust values out of them.

use std::fmt;
use std::ops::Index;
use std::sync::Arc;

use crate::Database;
use crate::error::{Error, Result};
use crate::query::Step;
use crate::value::{FromValue, Value};

/// The rows that a query finds, or what `RETURNING` gives back, one at a time.
/// Comes from [`Database::query`](crate::Database::query).
///
/// With `RETURNING`, the statement is done by the time that there is a row.
/// Otherwise, this reads the database while it is used, so the whole result doesn't have to
/// fit in memory. It sees the database as it was when the query began, whatever
/// others commit meanwhile. That lasts until [`next`](Iterator::next) returns
/// `None` or an error, or this is dropped. Don't keep it for longer than
/// necessary, because until then, the log files can't be emptied and grow.
///
/// An error ends the query. Like any other, it aborts an open transaction.
pub struct Rows<'db> {
    db: &'db mut Database,
    columns: Arc<[String]>,
    input: Input,
}

/// Where the rows come from.
enum Input {
    Query(Box<dyn Step>),
    /// What a statement has returned, which is done. This doesn't need the
    /// database any more.
    List(std::vec::IntoIter<Vec<Value>>),
}

impl Input {
    fn none() -> Input {
        Input::List(Vec::new().into_iter())
    }
}

impl<'db> Rows<'db> {
    pub(crate) fn new(db: &'db mut Database, columns: Vec<String>, step: Box<dyn Step>) -> Self {
        Rows {
            db,
            columns: columns.into(),
            input: Input::Query(step),
        }
    }

    pub(crate) fn of_list(
        db: &'db mut Database,
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    ) -> Self {
        Rows {
            db,
            columns: columns.into(),
            input: Input::List(rows.into_iter()),
        }
    }

    /// The names of the columns.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }
}

impl Iterator for Rows<'_> {
    type Item = Result<Row>;

    fn next(&mut self) -> Option<Result<Row>> {
        let result = match &mut self.input {
            Input::List(rows) => Ok(rows.next()),
            Input::Query(step) => {
                let result = self.db.next_row(step.as_mut());
                if !matches!(result, Ok(Some(_))) {
                    self.input = Input::none();
                    self.db.end_query(result.as_ref().err());
                }
                result
            }
        };
        let columns = &self.columns;
        result.transpose().map(|values| {
            Ok(Row {
                columns: columns.clone(),
                values: values?,
            })
        })
    }
}

impl fmt::Debug for Rows<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("Rows");
        debug
            .field("columns", &self.columns)
            .finish_non_exhaustive()
    }
}

impl std::iter::FusedIterator for Rows<'_> {}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        if let Input::Query(_) = std::mem::replace(&mut self.input, Input::none()) {
            self.db.end_query(None);
        }
    }
}

/// One row of a query's result.
///
/// `row[0]` and `row["name"]` are the [`Value`]s in it, and panic if there is no
/// such column. [`Row::get`] converts them too, and returns an error instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    columns: Arc<[String]>,
    values: Vec<Value>,
}

impl Row {
    /// The value in a column, as a Rust type. The column is given by its place,
    /// counting from 0, or by its name.
    ///
    /// Fails if there is no such column, or if the value doesn't fit the type
    /// exactly. Only an `Option` can be `NULL`.
    ///
    /// Names are found whether they are in upper or lower case. If several
    /// columns have the same name, they can only be told apart by their places.
    pub fn get<'r, T: FromValue<'r>>(&'r self, column: impl Column) -> Result<T> {
        let place = column.place(&self.columns)?;
        T::from_value(&self.values[place]).map_err(|e| match e {
            Error::Type(message) => {
                Error::Type(format!("column '{}': {message}", self.columns[place]))
            }
            e => e,
        })
    }

    /// The names of the columns.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// The values, in the order of the columns.
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// The values, without copying them.
    pub fn into_values(self) -> Vec<Value> {
        self.values
    }
}

impl<C: Column> Index<C> for Row {
    type Output = Value;

    fn index(&self, column: C) -> &Value {
        match column.place(&self.columns) {
            Ok(place) => &self.values[place],
            Err(e) => panic!("{e}"),
        }
    }
}

/// How [`Row::get`] finds a column: a place, counting from 0, or a name.
pub trait Column: private::Column {}

impl Column for usize {}
impl Column for &str {}
impl Column for &String {}

mod private {
    pub trait Column {
        fn place(&self, columns: &[String]) -> crate::Result<usize>;
    }
}

impl private::Column for usize {
    fn place(&self, columns: &[String]) -> Result<usize> {
        if *self < columns.len() {
            return Ok(*self);
        }
        Err(Error::Semantic(format!(
            "the result has no column at place {self}, only {}",
            columns.len()
        )))
    }
}

impl private::Column for &String {
    fn place(&self, columns: &[String]) -> Result<usize> {
        self.as_str().place(columns)
    }
}

impl private::Column for &str {
    fn place(&self, columns: &[String]) -> Result<usize> {
        let find = |is_same: &dyn Fn(&str) -> bool| {
            let mut places = (0..columns.len()).filter(|&place| is_same(&columns[place]));
            let first = places.next()?;
            Some(match places.next() {
                None => Ok(first),
                Some(_) => Err(Error::Semantic(format!(
                    "the result has several columns called '{self}'"
                ))),
            })
        };
        find(&|name| name == *self)
            .or_else(|| find(&|name| name.eq_ignore_ascii_case(self)))
            .unwrap_or_else(|| {
                Err(Error::Semantic(format!(
                    "the result has no column '{self}'"
                )))
            })
    }
}
