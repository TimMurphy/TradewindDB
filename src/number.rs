//! Compares numbers of different types, and converts values to other types.

use std::borrow::Cow;
use std::cmp::Ordering;

use crate::decimal::{Decimal, MAX_DIGITS};
use crate::error::{Error, Result};
use crate::value::{DataType, Digits, Value};

/// 2^63, the first number that is too large for an `INTEGER`.
const INTEGER_END: f64 = 9_223_372_036_854_775_808.0;

/// Whether values of a type can be used for another without being asked for. They
/// may have to be converted with [`widen`].
pub fn can_widen(from: DataType, to: DataType) -> bool {
    use DataType::{Decimal, Integer, Real};
    from == to || matches!((from, to), (Integer | Decimal(_), Decimal(_) | Real))
}

/// The type that two types have in common: one that values of both can be used
/// for.
pub fn common(a: DataType, b: DataType) -> Option<DataType> {
    let any = DataType::Decimal(None);
    match (a, b) {
        (DataType::Decimal(_), DataType::Decimal(_)) if a != b => Some(any),
        (DataType::Decimal(_), DataType::Integer) | (DataType::Integer, DataType::Decimal(_)) => {
            Some(any)
        }
        _ if can_widen(a, b) => Some(b),
        _ if can_widen(b, a) => Some(a),
        _ => None,
    }
}

pub fn is_number(data_type: DataType) -> bool {
    can_widen(data_type, DataType::Real)
}

pub fn is_decimal(data_type: DataType) -> bool {
    matches!(data_type, DataType::Decimal(_))
}

/// Whether a value that is stored belongs to a column of this type.
pub fn fits(value: &Value, data_type: DataType) -> bool {
    match (value, data_type) {
        (Value::Null, _) => true,
        (Value::Decimal(decimal), DataType::Decimal(Some(Digits { precision, scale }))) => {
            decimal.scale() == scale && decimal.has_digits(precision)
        }
        // Comparing two of them as a whole is slower, and each value that is read
        // comes here.
        _ => matches!(
            (value, data_type),
            (Value::Integer(_), DataType::Integer)
                | (Value::Real(_), DataType::Real)
                | (Value::Text(_), DataType::Text)
                | (Value::Blob(_), DataType::Blob)
                | (Value::Boolean(_), DataType::Boolean)
                | (Value::Date(_), DataType::Date)
                | (Value::Timestamp(_), DataType::Timestamp)
        ),
    }
}

/// Makes a `REAL` out of the result of a calculation. `what` describes that.
pub fn real(result: f64, what: impl FnOnce() -> String) -> Result<Value> {
    match result.is_finite() {
        // There is only one zero.
        true => Ok(Value::Real(result + 0.0)),
        false => Err(Error::Arithmetic(format!("{} is out of range", what()))),
    }
}

/// Compares the exact values.
pub fn compare(integer: i64, real: f64) -> Ordering {
    if real >= INTEGER_END {
        Ordering::Less
    } else if real < -INTEGER_END {
        Ordering::Greater
    } else {
        let whole = real.trunc();
        let rest = 0.0f64.partial_cmp(&(real - whole));
        integer
            .cmp(&(whole as i64))
            .then(rest.unwrap_or(Ordering::Equal))
    }
}

/// The `INTEGER` that is the same number, if there is one.
fn to_integer(real: f64) -> Option<i64> {
    let is_whole = real.trunc() == real && (-INTEGER_END..INTEGER_END).contains(&real);
    is_whole.then_some(real as i64)
}

/// Numbers that are equal become the same value, whatever their types. Only a
/// `REAL` and a `DECIMAL` don't, because one has to be converted to compare them.
pub fn normalize(value: &Value) -> Cow<'_, Value> {
    match value {
        Value::Real(real) => match to_integer(*real) {
            Some(integer) => Cow::Owned(Value::Integer(integer)),
            None => Cow::Borrowed(value),
        },
        Value::Decimal(decimal) if decimal.is_whole() => match decimal.to_integer() {
            Some(integer) => Cow::Owned(Value::Integer(integer)),
            None => Cow::Borrowed(value),
        },
        _ => Cow::Borrowed(value),
    }
}

/// The largest value of a type that isn't larger than some number, and whether it
/// is the same. `None` if all values of the type are larger. Values that aren't
/// numbers have the right type already.
pub fn floor(value: Value, data_type: DataType) -> Option<(Value, bool)> {
    Some(match (value, data_type) {
        (Value::Real(real), DataType::Integer) => {
            if real < -INTEGER_END {
                return None;
            }
            let floor = real.floor();
            (Value::Integer(floor as i64), to_integer(real).is_some())
        }
        (Value::Integer(integer), DataType::Real) => {
            let real = integer as f64;
            match compare(integer, real) {
                Ordering::Equal => (Value::Real(real), true),
                Ordering::Greater => (Value::Real(real), false),
                Ordering::Less => (Value::Real(real.next_down()), false),
            }
        }
        (Value::Decimal(decimal), DataType::Integer) => {
            if decimal < Decimal::from_integer(i64::MIN) {
                return None;
            }
            match decimal
                .floor(0)
                .and_then(|(floor, exact)| Some((floor.to_integer()?, exact)))
            {
                Some((floor, exact)) => (Value::Integer(floor), exact),
                None => (Value::Integer(i64::MAX), false),
            }
        }
        (Value::Integer(integer), DataType::Decimal(_)) => {
            return floor(Value::Decimal(Decimal::from_integer(integer)), data_type);
        }
        (Value::Decimal(decimal), DataType::Decimal(Some(Digits { precision, scale }))) => {
            let floor = decimal.floor(scale);
            match floor.filter(|(floor, _)| floor.has_digits(precision)) {
                Some((floor, exact)) => (Value::Decimal(floor), exact),
                None if decimal < Decimal::from_integer(0) => return None,
                None => {
                    let digits = 10i128.pow(precision.into()) - 1;
                    let largest = Decimal::new(digits, scale);
                    (largest.map_or(Value::Null, Value::Decimal), false)
                }
            }
        }
        (value, _) => (value, true),
    })
}

/// Makes a number fit its type.
fn limit(decimal: Decimal, digits: Option<Digits>) -> Result<Value> {
    let Some(Digits { precision, scale }) = digits else {
        return Ok(Value::Decimal(decimal));
    };
    let rounded = decimal.round(scale.into());
    let rounded = rounded.filter(|rounded| rounded.has_digits(precision));
    let rounded = rounded.ok_or_else(|| {
        let data_type = DataType::Decimal(digits);
        Error::Arithmetic(format!("{decimal} is out of range for {data_type}"))
    })?;
    Ok(Value::Decimal(rounded))
}

/// Converts a value to a type that it can be used for without being asked for. Only
/// a `DECIMAL` may be rounded.
pub fn widen(value: Value, data_type: DataType) -> Result<Value> {
    match (&value, data_type) {
        (Value::Integer(integer), DataType::Real) => {
            let real = *integer as f64;
            if compare(*integer, real).is_ne() {
                return Err(Error::Arithmetic(format!(
                    "{integer} can't be a REAL without being rounded, which needs a CAST"
                )));
            }
            Ok(Value::Real(real))
        }
        (Value::Decimal(decimal), DataType::Real) => Ok(Value::Real(decimal.to_real())),
        (Value::Integer(integer), DataType::Decimal(digits)) => {
            limit(Decimal::from_integer(*integer), digits)
        }
        (Value::Decimal(decimal), DataType::Decimal(digits)) => limit(decimal.clone(), digits),
        _ => Ok(value),
    }
}

/// Whether `CAST` can convert values of a type to another.
pub fn can_cast(from: DataType, to: DataType) -> bool {
    from == to
        || from == DataType::Text
        || to == DataType::Text
        || is_number(from) && is_number(to)
        || matches!(
            (from, to),
            (DataType::Integer, DataType::Boolean)
                | (DataType::Boolean, DataType::Integer)
                | (DataType::Date, DataType::Timestamp)
                | (DataType::Timestamp, DataType::Date)
        )
}

pub fn cast(value: Value, data_type: DataType) -> Result<Value> {
    Ok(match (value, data_type) {
        (Value::Null, _) => Value::Null,
        (Value::Text(text), DataType::Text) => Value::Text(text),
        // These have the same content.
        (Value::Text(text), DataType::Blob) => Value::Blob(text.into_bytes().into()),
        (Value::Blob(bytes), DataType::Text) => match String::from_utf8(bytes.into()) {
            Ok(text) => Value::Text(text),
            Err(_) => {
                let message = "a BLOB that isn't UTF-8 can't be converted to TEXT";
                return Err(Error::Arithmetic(message.into()));
            }
        },
        (Value::Date(date), DataType::Timestamp) => Value::Timestamp(date.into()),
        (Value::Timestamp(time), DataType::Date) => Value::Date(time.date()),
        (Value::Text(text), _) => parse(&text, data_type)?,
        (value, DataType::Text) => Value::Text(value.to_string()),
        (Value::Integer(integer), DataType::Real) => Value::Real(integer as f64),
        (Value::Integer(integer), DataType::Boolean) => Value::Boolean(integer != 0),
        (Value::Boolean(boolean), DataType::Integer) => Value::Integer(boolean.into()),
        (Value::Real(real), DataType::Integer) => {
            // This rounds halves away from zero.
            let integer = to_integer(real.round());
            Value::Integer(integer.ok_or_else(|| {
                Error::Arithmetic(format!("{} is out of range for INTEGER", Value::Real(real)))
            })?)
        }
        (Value::Real(real), DataType::Decimal(digits)) => {
            let text = Value::Real(real).to_string();
            let Some((decimal, _)) = parse_decimal(&text, digits) else {
                return Err(Error::Arithmetic(format!(
                    "{text} is out of range for {data_type}"
                )));
            };
            limit(decimal, digits)?
        }
        (Value::Decimal(decimal), DataType::Integer) => {
            let integer = decimal.to_integer();
            Value::Integer(integer.ok_or_else(|| {
                Error::Arithmetic(format!("{decimal} is out of range for INTEGER"))
            })?)
        }
        (value, _) => widen(value, data_type)?,
    })
}

/// Reads a number and rounds it, if it is too long. Rounding it again for its type
/// then makes no difference, as it would with more digits.
fn parse_decimal(text: &str, digits: Option<Digits>) -> Option<(Decimal, bool)> {
    Decimal::parse_rounded(text, digits.map_or(MAX_DIGITS, |digits| digits.scale))
}

/// The value that a text stands for. Spaces around it don't matter.
fn parse(text: &str, data_type: DataType) -> Result<Value> {
    let trimmed = text.trim_matches([' ', '\t', '\r', '\n']);
    let value = match data_type {
        DataType::Decimal(digits) => match parse_decimal(trimmed, digits) {
            Some((decimal, _)) => return limit(decimal, digits),
            None => None,
        },
        DataType::Integer => trimmed.parse().ok().map(Value::Integer),
        DataType::Real => parse_real(trimmed),
        DataType::Boolean if trimmed.eq_ignore_ascii_case("true") => Some(Value::Boolean(true)),
        DataType::Boolean if trimmed.eq_ignore_ascii_case("false") => Some(Value::Boolean(false)),
        DataType::Date => trimmed.parse().ok().map(Value::Date),
        DataType::Timestamp => trimmed.parse().ok().map(Value::Timestamp),
        DataType::Blob | DataType::Boolean | DataType::Text => None,
    };
    value.ok_or_else(|| {
        // It can be long.
        let mut start: String = text.chars().take(50).collect();
        if start.len() < text.len() {
            start.push_str("...");
        }
        Error::Arithmetic(format!("'{start}' can't be converted to {data_type}"))
    })
}

/// Reads a number that isn't too large for a `REAL`.
pub fn parse_real(text: &str) -> Option<Value> {
    // Rust would also take names, such as "inf".
    let is_number = text
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-'));
    let real: f64 = text.parse().ok().filter(|_| is_number)?;
    real.is_finite().then_some(Value::Real(real + 0.0))
}

/// Rounds a number to this many digits after the point, where a negative number
/// means tens, hundreds and so on. Halves are rounded away from zero, as the
/// number is written. Returns `None` if the result is too large.
pub fn round(value: &Value, places: i64) -> Option<Value> {
    Some(match value {
        Value::Integer(_) if places >= 0 => value.clone(),
        Value::Integer(integer) => {
            let rounded = Decimal::from_integer(*integer).round(places)?;
            Value::Integer(rounded.to_integer()?)
        }
        // This never adds digits.
        Value::Decimal(decimal) if places >= decimal.scale().into() => value.clone(),
        Value::Decimal(decimal) => Value::Decimal(decimal.round(places)?),
        Value::Real(real) => {
            // The number as it is written, such as 1.25 and 3 for 1250.
            let text = format!("{real:e}");
            let (digits, exponent) = text.split_once('e')?;
            let (digits, _) = Decimal::parse(digits)?;
            let places = places.saturating_add(exponent.parse().ok()?);
            if places >= digits.scale().into() {
                return Some(value.clone());
            }
            parse_real(&format!("{}e{exponent}", digits.round(places)?))?
        }
        _ => Value::Null,
    })
}

/// Calculates the mean of `count` values. Exact numbers have an exact sum.
pub fn mean(sum: &Value, count: i64) -> Result<Value> {
    match sum {
        Value::Decimal(sum) => {
            let mean = sum.divide(&Decimal::from_integer(count));
            let error = || Error::Arithmetic("an AVG has too many digits".into());
            mean.map(Value::Decimal).ok_or_else(error)
        }
        Value::Real(sum) => real(sum / count as f64, || "an AVG".into()),
        _ => Ok(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::Random;

    fn reals() -> Vec<f64> {
        let ends = [
            0.0,
            0.5,
            1.0,
            1.5,
            9_007_199_254_740_992.0,
            INTEGER_END,
            1e300,
        ];
        let ends = ends.iter().flat_map(|real| [*real, -*real]);
        let ends = ends.flat_map(|real| [real.next_down(), real, real.next_up()]);
        ends.collect()
    }

    fn integers() -> Vec<i64> {
        let ends = [0, 1, 9_007_199_254_740_992, i64::MAX - 1, i64::MIN + 1];
        let ends = ends.iter().flat_map(|i| [i - 1, *i, i + 1]);
        ends.flat_map(|i| [i, i.saturating_neg()]).collect()
    }

    /// Both numbers as whole numbers of 2^-60, if the real one is small enough.
    fn compare_slowly(integer: i64, real: f64) -> Ordering {
        if real.abs() >= 2.0 * INTEGER_END {
            return 0.0f64.partial_cmp(&real).unwrap();
        }
        let scaled = real * 2.0f64.powi(60);
        // Smaller parts only matter for their sign.
        let rest = 0.0f64.partial_cmp(&(scaled - scaled.trunc())).unwrap();
        ((i128::from(integer)) << 60)
            .cmp(&(scaled.trunc() as i128))
            .then(rest)
    }

    #[test]
    fn integers_and_reals_have_one_order() {
        for real in reals() {
            for integer in integers() {
                let expected = compare_slowly(integer, real);
                assert_eq!(compare(integer, real), expected, "{integer}, {real:?}");
                let (a, b) = (Value::Integer(integer), Value::Real(real));
                assert_eq!(a.sql_cmp(&b), Some(expected));
                assert_eq!(b.sql_cmp(&a), Some(expected.reverse()));
                assert_eq!(normalize(&a) == normalize(&b), expected.is_eq());
            }
        }
    }

    /// Whether `a < b` and so on can be found out with what `floor` gives.
    #[test]
    fn floors_are_next_to_the_number() {
        for real in reals() {
            let floor = floor(Value::Real(real), DataType::Integer);
            for integer in integers() {
                let order = compare(integer, real);
                match &floor {
                    None => assert!(order.is_gt()),
                    Some((Value::Integer(floor), exact)) => {
                        assert_eq!(integer <= *floor, order.is_le(), "{integer}, {real:?}");
                        assert_eq!(*exact && integer == *floor, order.is_eq());
                    }
                    other => panic!("{other:?}"),
                }
            }
        }
        for integer in integers() {
            let Some((Value::Real(floor), exact)) = floor(Value::Integer(integer), DataType::Real)
            else {
                panic!("{integer}");
            };
            assert_eq!(compare(integer, floor).is_eq(), exact);
            assert!(compare(integer, floor).is_ge() && compare(integer, floor.next_up()).is_lt());
        }
    }

    /// Columns of few digits, compared with all numbers around their limits.
    #[test]
    fn floors_of_decimals_are_next_to_the_number() {
        let number = |digits, scale| Value::Decimal(Decimal::new(digits, scale).unwrap());
        for data_type in [(2, 0), (2, 1), (3, 2), (2, 2)]
            .map(|(precision, scale)| DataType::Decimal(Some(Digits { precision, scale })))
        {
            let DataType::Decimal(Some(Digits { precision, scale })) = data_type else {
                unreachable!()
            };
            let end = 10i128.pow(precision.into());
            for digits in -2500..2500 {
                let wanted = number(digits, [0, 1, 2, 3][digits.unsigned_abs() as usize % 4]);
                let found = floor(wanted.clone(), data_type);
                for digits in 1 - end..end {
                    let value = number(digits, scale);
                    assert!(fits(&value, data_type));
                    let order = value.sql_cmp(&wanted).unwrap();
                    match &found {
                        None => assert!(order.is_gt()),
                        Some((floor, exact)) => {
                            assert!(fits(floor, data_type));
                            let to_floor = value.sql_cmp(floor).unwrap();
                            assert_eq!(to_floor.is_le(), order.is_le(), "{value}, {wanted}");
                            assert_eq!(*exact && to_floor.is_eq(), order.is_eq());
                        }
                    }
                }
            }
        }
        for (text, expected) in [
            ("-9223372036854775808.5", None),
            ("-9223372036854775807.5", Some((i64::MIN, false))),
            ("9223372036854775807.0", Some((i64::MAX, true))),
            ("9223372036854775807.5", Some((i64::MAX, false))),
            ("99999999999999999999", Some((i64::MAX, false))),
        ] {
            let found = floor(Value::Decimal(text.parse().unwrap()), DataType::Integer);
            let expected = expected.map(|(floor, exact)| (Value::Integer(floor), exact));
            assert_eq!(found, expected, "{text}");
        }
    }

    #[test]
    fn texts_become_numbers_and_back() {
        let mut random = Random::new(1);
        for _ in 0..10_000 {
            let real = f64::from_bits(random.below(u64::MAX));
            if real.is_finite() {
                let text = Value::Real(real).to_string();
                assert_eq!(
                    cast(Value::Text(text), DataType::Real).unwrap(),
                    Value::Real(real)
                );
            }
        }
        for text in [
            "", " ", "inf", "NaN", "infinity", "1e999", "1,5", "1 2", "0x1", "e5",
        ] {
            let result = cast(Value::Text(text.into()), DataType::Real);
            assert!(matches!(result, Err(Error::Arithmetic(_))), "{text}");
        }
        for (text, real) in [(" 1 ", 1.0), ("-.5e1", -5.0), ("1e-999", 0.0), ("+2.", 2.0)] {
            let result = cast(Value::Text(text.into()), DataType::Real).unwrap();
            assert_eq!(result, Value::Real(real));
        }
    }
}
