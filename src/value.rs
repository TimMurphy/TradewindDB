use std::cmp::Ordering;
use std::fmt;

use crate::error::{Error, Result};

/// The type of a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Integer,
    Text,
    Boolean,
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DataType::Integer => "INTEGER",
            DataType::Text => "TEXT",
            DataType::Boolean => "BOOLEAN",
        })
    }
}

/// A single SQL value.
///
/// `==` on this type is plain Rust equality, in which `Null == Null`. SQL
/// comparison, in which `NULL` equals nothing, is [`Value::sql_cmp`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Value {
    Null,
    Integer(i64),
    Text(String),
    Boolean(bool),
}

impl Value {
    /// The value's type, or `None` for `NULL`, which belongs to every type.
    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Integer(_) => Some(DataType::Integer),
            Value::Text(_) => Some(DataType::Text),
            Value::Boolean(_) => Some(DataType::Boolean),
        }
    }

    /// Compares two values as SQL does. The result is `None` (unknown) if
    /// either is `NULL`, or if their types differ.
    pub fn sql_cmp(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Integer(a), Value::Integer(b)) => Some(a.cmp(b)),
            (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
            (Value::Boolean(a), Value::Boolean(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }
}

impl Value {
    /// The order for sorting, in which `NULL` comes first, as in an index. Only
    /// values of the same type are sorted together.
    pub(crate) fn sort_cmp(&self, other: &Value) -> Ordering {
        match (self, other) {
            (Value::Null, Value::Null) => Ordering::Equal,
            (Value::Null, _) => Ordering::Less,
            (_, Value::Null) => Ordering::Greater,
            _ => self.sql_cmp(other).unwrap_or(Ordering::Equal),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Null => f.write_str("NULL"),
            Value::Integer(i) => write!(f, "{i}"),
            Value::Text(s) => f.write_str(s),
            Value::Boolean(true) => f.write_str("TRUE"),
            Value::Boolean(false) => f.write_str("FALSE"),
        }
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Value {
        Value::Text(text.into())
    }
}

impl From<String> for Value {
    fn from(text: String) -> Value {
        Value::Text(text)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Value {
        Value::Boolean(value)
    }
}

/// `None` becomes `NULL`.
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Value {
        value.map_or(Value::Null, T::into)
    }
}

/// A Rust type that a [`Value`] can be converted to, as in
/// [`Row::get`](crate::Row::get).
pub trait FromValue<'v>: Sized {
    /// Fails with [`Error::Type`] if the value doesn't fit the type exactly.
    /// Nothing is rounded or converted between texts and numbers.
    fn from_value(value: &'v Value) -> Result<Self>;
}

fn wrong_type(value: &Value, wanted: &str) -> Error {
    Error::Type(match value.data_type() {
        None => format!("NULL is not {wanted}"),
        Some(data_type) => format!("a value of type {data_type} is not {wanted}"),
    })
}

macro_rules! integers {
    ($($integer:ty)*) => {$(
        impl FromValue<'_> for $integer {
            fn from_value(value: &Value) -> Result<$integer> {
                match value {
                    Value::Integer(i) => <$integer>::try_from(*i).map_err(|_| {
                        Error::Type(format!("{i} doesn't fit {}", stringify!($integer)))
                    }),
                    _ => Err(wrong_type(value, "a number")),
                }
            }
        }
    )*};
}

integers!(i8 i16 i32 i64 i128 isize u8 u16 u32 u64 u128 usize);

/// Only for types of which every value fits an `INTEGER`.
macro_rules! from_integers {
    ($($integer:ty)*) => {$(
        impl From<$integer> for Value {
            fn from(value: $integer) -> Value {
                Value::Integer(value.into())
            }
        }
    )*};
}

from_integers!(i8 i16 i32 i64 u8 u16 u32);

impl FromValue<'_> for bool {
    fn from_value(value: &Value) -> Result<bool> {
        match value {
            Value::Boolean(value) => Ok(*value),
            _ => Err(wrong_type(value, "a boolean")),
        }
    }
}

impl<'v> FromValue<'v> for &'v str {
    fn from_value(value: &'v Value) -> Result<&'v str> {
        match value {
            Value::Text(text) => Ok(text),
            _ => Err(wrong_type(value, "a text")),
        }
    }
}

impl FromValue<'_> for String {
    fn from_value(value: &Value) -> Result<String> {
        <&str>::from_value(value).map(String::from)
    }
}

/// `NULL` becomes `None`.
impl<'v, T: FromValue<'v>> FromValue<'v> for Option<T> {
    fn from_value(value: &'v Value) -> Result<Option<T>> {
        match value {
            Value::Null => Ok(None),
            value => T::from_value(value).map(Some),
        }
    }
}

impl FromValue<'_> for Value {
    fn from_value(value: &Value) -> Result<Value> {
        Ok(value.clone())
    }
}

impl<'v> FromValue<'v> for &'v Value {
    fn from_value(value: &'v Value) -> Result<&'v Value> {
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_like_sql() {
        let text = |s: &str| Value::Text(s.into());
        assert_eq!(
            Value::Integer(-1).sql_cmp(&Value::Integer(2)),
            Some(Ordering::Less)
        );
        assert_eq!(text("b").sql_cmp(&text("a")), Some(Ordering::Greater));
        assert_eq!(
            Value::Boolean(false).sql_cmp(&Value::Boolean(true)),
            Some(Ordering::Less)
        );
        assert_eq!(Value::Null.sql_cmp(&Value::Null), None);
        assert_eq!(Value::Integer(1).sql_cmp(&text("1")), None);
    }
}
