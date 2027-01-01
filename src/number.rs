//! Compares numbers of different types, and converts values to other types.

use std::borrow::Cow;
use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::value::{DataType, Value};

/// 2^63, the first number that is too large for an `INTEGER`.
const INTEGER_END: f64 = 9_223_372_036_854_775_808.0;

/// The type that two types have in common: one that all values of both can be
/// converted to without being asked for.
pub fn common(a: DataType, b: DataType) -> Option<DataType> {
    match (a, b) {
        _ if a == b => Some(a),
        (DataType::Integer, DataType::Real) | (DataType::Real, DataType::Integer) => {
            Some(DataType::Real)
        }
        _ => None,
    }
}

pub fn is_number(data_type: DataType) -> bool {
    matches!(data_type, DataType::Integer | DataType::Real)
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

/// Numbers that are equal become the same value, whatever their types.
pub fn normalize(value: &Value) -> Cow<'_, Value> {
    match value {
        Value::Real(real) => match to_integer(*real) {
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
        (value, _) => (value, true),
    })
}

/// Converts a value to a type that it can be used for without being asked for.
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
            (DataType::Integer, DataType::Boolean) | (DataType::Boolean, DataType::Integer)
        )
}

pub fn cast(value: Value, data_type: DataType) -> Result<Value> {
    Ok(match (value, data_type) {
        (Value::Null, _) => Value::Null,
        (Value::Text(text), DataType::Text) => Value::Text(text),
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
        (value, _) => value,
    })
}

/// The value that a text stands for. Spaces around it don't matter.
fn parse(text: &str, data_type: DataType) -> Result<Value> {
    let trimmed = text.trim_matches([' ', '\t', '\r', '\n']);
    let value = match data_type {
        DataType::Integer => trimmed.parse().ok().map(Value::Integer),
        DataType::Real => parse_real(trimmed),
        DataType::Boolean if trimmed.eq_ignore_ascii_case("true") => Some(Value::Boolean(true)),
        DataType::Boolean if trimmed.eq_ignore_ascii_case("false") => Some(Value::Boolean(false)),
        DataType::Boolean | DataType::Text => None,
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
