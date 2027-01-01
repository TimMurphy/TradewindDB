//! The rows of a query, and getting Rust values out of them.

use std::ops::Index;
use std::sync::Arc;

use crate::Database;
use crate::error::{Error, Result};
use crate::query::Step;
use crate::value::{FromValue, Value};

/// The rows that a query finds, one at a time. Comes from
/// [`Database::query`](crate::Database::query).
///
/// This reads the database while it is used, so the whole result doesn't have to
/// fit in memory. It sees the database as it was when the query began, whatever
/// others commit meanwhile. That lasts until [`next`](Iterator::next) returns
/// `None` or an error, or this is dropped. Don't keep it for longer than
/// necessary, because until then, the log files can't be emptied and grow.
///
/// An error ends the query. Like any other, it aborts an open transaction.
pub struct Rows<'db> {
    db: &'db mut Database,
    columns: Arc<[String]>,
    /// `None` once the query has ended.
    step: Option<Box<dyn Step>>,
}

impl<'db> Rows<'db> {
    pub(crate) fn new(db: &'db mut Database, columns: Vec<String>, step: Box<dyn Step>) -> Self {
        Rows {
            db,
            columns: columns.into(),
            step: Some(step),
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
        let step = self.step.as_mut()?;
        let result = self.db.next_row(step.as_mut());
        if !matches!(result, Ok(Some(_))) {
            self.step = None;
            self.db.end_query(result.is_err());
        }
        let columns = &self.columns;
        result.transpose().map(|values| {
            Ok(Row {
                columns: columns.clone(),
                values: values?,
            })
        })
    }
}

impl std::iter::FusedIterator for Rows<'_> {}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        if self.step.take().is_some() {
            self.db.end_query(false);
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

    pub fn values(&self) -> &[Value] {
        &self.values
    }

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
