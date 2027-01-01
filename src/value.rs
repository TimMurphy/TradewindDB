use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};

use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::number;
use crate::time::{Date, Timestamp};

/// The type of a column. Later versions can have more of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DataType {
    /// A whole number with 64 bits and a sign.
    Integer,
    /// A floating-point number with 64 bits.
    Real,
    /// An exact number. A column always has limits for the digits. Calculations
    /// don't, other than that no number can have more than 38.
    Decimal(Option<Digits>),
    /// Any text in Unicode.
    Text,
    /// Any bytes.
    Blob,
    /// `TRUE` or `FALSE`.
    Boolean,
    /// A day, from the year 1 to 9999.
    Date,
    /// A point in time, in UTC and with microseconds.
    Timestamp,
}

/// How many digits a `DECIMAL` can have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Digits {
    /// In all, from 1 to 38.
    pub precision: u8,
    /// How many of these are after the point.
    pub scale: u8,
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DataType::Integer => "INTEGER",
            DataType::Real => "REAL",
            DataType::Decimal(None) => "DECIMAL",
            DataType::Decimal(Some(Digits { precision, scale })) => {
                return write!(f, "DECIMAL({precision}, {scale})");
            }
            DataType::Text => "TEXT",
            DataType::Blob => "BLOB",
            DataType::Boolean => "BOOLEAN",
            DataType::Date => "DATE",
            DataType::Timestamp => "TIMESTAMP",
        })
    }
}

/// A single SQL value.
///
/// `==` on this type is plain Rust equality, in which `Null == Null`. SQL
/// comparison, in which `NULL` equals nothing, is [`Value::sql_cmp`]. Values of
/// different types are never `==`, even if they are the same number.
///
/// Later versions can have more types.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Value {
    /// No value, which a column of any type can have.
    Null,
    /// An `INTEGER`.
    Integer(i64),
    /// A `REAL`. Is never infinite or `NaN`. Statements refuse such a value.
    Real(f64),
    /// A `DECIMAL`.
    Decimal(Decimal),
    /// A `TEXT`.
    Text(String),
    /// A `BLOB`.
    Blob(Box<[u8]>),
    /// A `BOOLEAN`.
    Boolean(bool),
    /// A `DATE`.
    Date(Date),
    /// A `TIMESTAMP`.
    Timestamp(Timestamp),
}

impl PartialEq for Value {
    fn eq(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Null, Value::Null) => true,
            (Value::Integer(a), Value::Integer(b)) => a == b,
            (Value::Real(a), Value::Real(b)) => a.total_cmp(b).is_eq() || a == b,
            (Value::Decimal(a), Value::Decimal(b)) => a == b,
            (Value::Text(a), Value::Text(b)) => a == b,
            (Value::Blob(a), Value::Blob(b)) => a == b,
            (Value::Boolean(a), Value::Boolean(b)) => a == b,
            (Value::Date(a), Value::Date(b)) => a == b,
            (Value::Timestamp(a), Value::Timestamp(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for Value {}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Value::Null => {}
            Value::Integer(i) => i.hash(state),
            // Both zeros are the same.
            Value::Real(r) => (r + 0.0).to_bits().hash(state),
            Value::Decimal(d) => d.hash(state),
            Value::Text(s) => s.hash(state),
            Value::Blob(bytes) => bytes.hash(state),
            Value::Boolean(b) => b.hash(state),
            Value::Date(date) => date.hash(state),
            Value::Timestamp(time) => time.hash(state),
        }
    }
}

fn compare_decimal(a: &Decimal, b: &Value) -> Option<Ordering> {
    match b {
        Value::Decimal(b) => Some(a.cmp(b)),
        Value::Integer(b) => Some(a.cmp(&Decimal::from_integer(*b))),
        Value::Real(b) => a.to_real().partial_cmp(b),
        _ => None,
    }
}

/// Is only equal to a value that is also written the same, which matters for
/// decimals: `1.5` and `1.50` are different expressions.
#[derive(Debug, Clone)]
pub struct Exact(pub Value);

impl PartialEq for Exact {
    fn eq(&self, other: &Exact) -> bool {
        let same_scale = match (&self.0, &other.0) {
            (Value::Decimal(a), Value::Decimal(b)) => a.scale() == b.scale(),
            _ => true,
        };
        same_scale && self.0 == other.0
    }
}

impl Value {
    /// The value's type, or `None` for `NULL`, which belongs to every type.
    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Integer(_) => Some(DataType::Integer),
            Value::Real(_) => Some(DataType::Real),
            Value::Decimal(_) => Some(DataType::Decimal(None)),
            Value::Text(_) => Some(DataType::Text),
            Value::Blob(_) => Some(DataType::Blob),
            Value::Boolean(_) => Some(DataType::Boolean),
            Value::Date(_) => Some(DataType::Date),
            Value::Timestamp(_) => Some(DataType::Timestamp),
        }
    }

    /// Compares two values as SQL does. The result is `None` (unknown) if
    /// either is `NULL`, or if their types differ and aren't both numbers. To be
    /// compared with a `REAL`, a `DECIMAL` is rounded to one.
    pub fn sql_cmp(&self, other: &Value) -> Option<Ordering> {
        match (self, other) {
            (Value::Integer(a), Value::Integer(b)) => Some(a.cmp(b)),
            (Value::Real(a), Value::Real(b)) => a.partial_cmp(b),
            (Value::Integer(a), Value::Real(b)) => Some(number::compare(*a, *b)),
            (Value::Real(a), Value::Integer(b)) => Some(number::compare(*b, *a).reverse()),
            (Value::Decimal(a), b) => compare_decimal(a, b),
            (a, Value::Decimal(b)) => compare_decimal(b, a).map(Ordering::reverse),
            (Value::Text(a), Value::Text(b)) => Some(a.cmp(b)),
            (Value::Blob(a), Value::Blob(b)) => Some(a.cmp(b)),
            (Value::Boolean(a), Value::Boolean(b)) => Some(a.cmp(b)),
            (Value::Date(a), Value::Date(b)) => Some(a.cmp(b)),
            (Value::Timestamp(a), Value::Timestamp(b)) => Some(a.cmp(b)),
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
            // Always has a point or an exponent, and as many digits as it takes to
            // tell it from all others.
            Value::Real(r) => write!(f, "{r:?}"),
            Value::Decimal(d) => write!(f, "{d}"),
            Value::Text(s) => f.write_str(s),
            Value::Blob(bytes) => {
                f.write_str("X'")?;
                bytes.iter().try_for_each(|byte| write!(f, "{byte:02X}"))?;
                f.write_str("'")
            }
            Value::Date(date) => write!(f, "{date}"),
            Value::Timestamp(time) => write!(f, "{time}"),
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

impl From<&[u8]> for Value {
    fn from(bytes: &[u8]) -> Value {
        Value::Blob(bytes.into())
    }
}

impl From<Vec<u8>> for Value {
    fn from(bytes: Vec<u8>) -> Value {
        Value::Blob(bytes.into())
    }
}

impl From<Date> for Value {
    fn from(date: Date) -> Value {
        Value::Date(date)
    }
}

impl From<Timestamp> for Value {
    fn from(time: Timestamp) -> Value {
        Value::Timestamp(time)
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
                    _ => Err(wrong_type(value, "a whole number")),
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

impl From<Decimal> for Value {
    fn from(value: Decimal) -> Value {
        Value::Decimal(value)
    }
}

/// Also takes an `INTEGER`.
impl FromValue<'_> for Decimal {
    fn from_value(value: &Value) -> Result<Decimal> {
        match value {
            Value::Decimal(decimal) => Ok(decimal.clone()),
            Value::Integer(i) => Ok(Decimal::from_integer(*i)),
            _ => Err(wrong_type(value, "an exact number")),
        }
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Value {
        Value::Real(value)
    }
}

/// Every `f32` is also an `f64`.
impl From<f32> for Value {
    fn from(value: f32) -> Value {
        Value::Real(value.into())
    }
}

/// Also takes an `INTEGER`, if that doesn't have to be rounded.
impl FromValue<'_> for f64 {
    fn from_value(value: &Value) -> Result<f64> {
        match value {
            Value::Real(real) => Ok(*real),
            Value::Integer(i) => match number::compare(*i, *i as f64) {
                Ordering::Equal => Ok(*i as f64),
                _ => Err(Error::Type(format!("{i} doesn't fit f64"))),
            },
            _ => Err(wrong_type(value, "a number")),
        }
    }
}

impl<'v> FromValue<'v> for &'v [u8] {
    fn from_value(value: &'v Value) -> Result<&'v [u8]> {
        match value {
            Value::Blob(bytes) => Ok(bytes),
            _ => Err(wrong_type(value, "a BLOB")),
        }
    }
}

impl FromValue<'_> for Vec<u8> {
    fn from_value(value: &Value) -> Result<Vec<u8>> {
        <&[u8]>::from_value(value).map(<[u8]>::to_vec)
    }
}

impl FromValue<'_> for Date {
    fn from_value(value: &Value) -> Result<Date> {
        match value {
            Value::Date(date) => Ok(*date),
            _ => Err(wrong_type(value, "a date")),
        }
    }
}

impl FromValue<'_> for Timestamp {
    fn from_value(value: &Value) -> Result<Timestamp> {
        match value {
            Value::Timestamp(time) => Ok(*time),
            _ => Err(wrong_type(value, "a timestamp")),
        }
    }
}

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

    /// Queries copy and move many values.
    #[test]
    fn values_are_small() {
        assert!(size_of::<Value>() <= 24);
    }
}
