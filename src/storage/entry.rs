//! Encodes the entries of indexes.
//!
//! The key of an entry has the values of the index's columns, encoded so that
//! comparing the bytes gives the order of the values. Each value is a tag byte,
//! which puts `NULL` first, followed by its content:
//!
//! - An integer is 8 bytes, the highest first, with the sign bit flipped so that
//!   negative ones come before the others.
//! - A real number is its 8 bytes, the highest first, with the sign bit flipped.
//!   If it is negative, all other bits are flipped too, because a larger exponent
//!   makes it less.
//! - A decimal is all of its digits as one number of 16 bytes, like an integer. In
//!   a column, all have the same number of digits after the point.
//! - A date is its 4 bytes and a timestamp its 8, like an integer.
//! - Text is its UTF-8 bytes, which are in the order of the code points, and two
//!   zeros to mark the end. A zero in the text itself is followed by 255. The same goes
//!   for the bytes of a `BLOB`.
//! - The rest has no content.
//!
//! The id of the row follows, as 8 bytes with the highest first. In a unique
//! index it is the entry's value instead, so that no two rows can have the same
//! key. If one of the values is `NULL`, they can, and the id is in the key there
//! too.

use super::node::{Key, MAX_INDEX_VALUE, MAX_KEY};
use crate::error::{Error, Result};
use crate::value::Value;

const NULL: u8 = 0;
const INTEGER: u8 = 1;
const TEXT: u8 = 2;
const FALSE: u8 = 3;
const TRUE: u8 = 4;
const REAL: u8 = 5;
const DECIMAL: u8 = 6;
const BLOB: u8 = 7;
const DATE: u8 = 8;
const TIMESTAMP: u8 = 9;

/// The part of a key that stands for these values, which may be only those of
/// the first columns of an index. Keys with these values start with it.
pub fn encode(values: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    encode_into(values, &mut bytes);
    bytes
}

/// Adds the part of a key that stands for these values to `bytes`.
pub fn encode_into<'v>(values: impl IntoIterator<Item = &'v Value>, bytes: &mut Vec<u8>) {
    for value in values {
        match value {
            Value::Null => bytes.push(NULL),
            Value::Integer(i) => {
                bytes.push(INTEGER);
                bytes.extend((i ^ i64::MIN).to_be_bytes());
            }
            Value::Real(r) => {
                bytes.push(REAL);
                let bits = (r + 0.0).to_bits();
                let flipped = match r.is_sign_negative() && *r != 0.0 {
                    true => !bits,
                    false => bits ^ 1 << 63,
                };
                bytes.extend(flipped.to_be_bytes());
            }
            Value::Decimal(d) => {
                bytes.push(DECIMAL);
                bytes.extend((d.digits() ^ i128::MIN).to_be_bytes());
            }
            Value::Date(date) => {
                bytes.push(DATE);
                bytes.extend((date.days() ^ i32::MIN).to_be_bytes());
            }
            Value::Timestamp(time) => {
                bytes.push(TIMESTAMP);
                bytes.extend((time.micros() ^ i64::MIN).to_be_bytes());
            }
            Value::Text(text) => {
                bytes.push(TEXT);
                encode_content(text.as_bytes(), bytes);
            }
            Value::Blob(content) => {
                bytes.push(BLOB);
                encode_content(content, bytes);
            }
            Value::Boolean(false) => bytes.push(FALSE),
            Value::Boolean(true) => bytes.push(TRUE),
        }
    }
}

fn encode_content(content: &[u8], bytes: &mut Vec<u8>) {
    for &byte in content {
        bytes.push(byte);
        if byte == 0 {
            bytes.push(255);
        }
    }
    bytes.extend([0, 0]);
}

/// The key and value of a row's entry in an index. `values` are those of the
/// index's columns. Fails if they are too large.
#[cfg(test)]
pub fn entry(values: &[Value], unique: bool, row: u64) -> Result<(Vec<u8>, Vec<u8>)> {
    let (mut key, mut value) = (encode(values), Vec::new());
    let id = row.to_be_bytes();
    if unique && !values.contains(&Value::Null) {
        value.extend(id);
    } else {
        key.extend(id);
    }
    key.check_size(&value)?;
    Ok((key, value))
}

/// Adds the key of a row's entry in an index to `bytes`, followed by its value, and
/// returns the length of the key. Fails if they are too large.
pub fn entry_into<'v>(
    values: impl Iterator<Item = &'v Value> + Clone,
    unique: bool,
    row: u64,
    bytes: &mut Vec<u8>,
) -> Result<usize> {
    let start = bytes.len();
    let has_null = values.clone().any(|value| *value == Value::Null);
    encode_into(values, bytes);
    let mut length = bytes.len() - start;
    // In a unique index, the id is the value.
    if !unique || has_null {
        length += size_of::<u64>();
    }
    bytes.extend(row.to_be_bytes());
    if length > MAX_KEY {
        bytes[start..start + length].to_vec().check_size(&[])?;
    }
    Ok(length)
}

/// The least key that is greater than all that start with `prefix`, if there is
/// one.
pub fn after(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|&byte| byte < 255)?;
    let mut key = prefix[..=last].to_vec();
    key[last] += 1;
    Some(key)
}

/// The id of the row that an entry is for.
pub fn row_id(key: &[u8], value: &[u8]) -> Result<u64> {
    let id = match value.len() {
        0 => key.last_chunk(),
        MAX_INDEX_VALUE => value.first_chunk(),
        _ => None,
    };
    let id = id.ok_or_else(|| Error::corrupt("an entry of an index is damaged"))?;
    Ok(u64::from_be_bytes(*id))
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::super::node::MAX_KEY;
    use super::*;
    use crate::testing::Random;
    use crate::{Date, Decimal, Timestamp};

    /// What keys have to agree with: `NULL` first, then as SQL compares.
    fn compare(a: &[Value], b: &[Value]) -> Ordering {
        for (a, b) in a.iter().zip(b) {
            let order = match (a, b) {
                (Value::Null, Value::Null) => Ordering::Equal,
                (Value::Null, _) => Ordering::Less,
                (_, Value::Null) => Ordering::Greater,
                _ => a.sql_cmp(b).unwrap(),
            };
            if order.is_ne() {
                return order;
            }
        }
        Ordering::Equal
    }

    fn integers() -> Vec<Value> {
        let integers = [i64::MIN, -256, -255, -1, 0, 1, 255, 256, i64::MAX];
        let mut values = vec![Value::Null];
        values.extend(integers.map(Value::Integer));
        values
    }

    fn reals() -> Vec<Value> {
        let positive = [0.0, 5e-324, 1e-300, 0.5, 1.0, 1.5, 2.0, 1e300, f64::MAX];
        let all = positive.iter().flat_map(|real| [-real, *real]);
        let mut values = vec![Value::Null];
        values.extend(all.map(Value::Real));
        values
    }

    fn decimals() -> Vec<Value> {
        let digits = [0, 1, 99, 1 << 64, 10i128.pow(38) - 1];
        let all = digits.iter().flat_map(|digits| [-digits, *digits]);
        let mut values = vec![Value::Null];
        values.extend(all.map(|digits| Value::Decimal(Decimal::new(digits, 2).unwrap())));
        values
    }

    fn texts() -> Vec<Value> {
        let texts = [
            "",
            "\0",
            "\0\0",
            "\0a",
            "\u{1}",
            "a",
            "a\0",
            "a\0\0",
            "a\0b",
            "a\u{1}",
            "ab",
            "b",
            "é",
            "\u{ffff}",
            "\u{10000}",
        ];
        let mut values = vec![Value::Null];
        values.extend(texts.map(|text| Value::Text(text.into())));
        values
    }

    fn blobs() -> Vec<Value> {
        let blobs: [&[u8]; 8] = [
            b"", b"\0", b"\0\0", b"\0\x01", b"a", b"a\xff", b"\xff", b"\xff\0",
        ];
        let mut values = vec![Value::Null];
        values.extend(blobs.map(Value::from));
        values
    }

    fn dates() -> Vec<Value> {
        let days = [-719_162, -256, -1, 0, 1, 255, 2_932_896];
        let mut values = vec![Value::Null];
        values.extend(days.map(|days| Value::Date(Date::from_days(days).unwrap())));
        values
    }

    fn timestamps() -> Vec<Value> {
        let micros = [-62_135_596_800_000_000, -256, -1, 0, 1, 1 << 40];
        let mut values = vec![Value::Null];
        values.extend(micros.map(|m| Value::Timestamp(Timestamp::from_micros(m).unwrap())));
        values
    }

    #[test]
    fn keys_are_in_the_order_of_the_values() {
        let booleans = vec![Value::Null, Value::Boolean(false), Value::Boolean(true)];
        for kind in [
            integers(),
            reals(),
            decimals(),
            texts(),
            blobs(),
            dates(),
            timestamps(),
            booleans,
        ] {
            for a in &kind {
                for b in &kind {
                    let (a, b) = (std::slice::from_ref(a), std::slice::from_ref(b));
                    assert_eq!(encode(a).cmp(&encode(b)), compare(a, b), "{a:?}, {b:?}");
                }
            }
        }
        // A difference in one column must not reach into the next.
        let mut random = Random::new(1);
        let (texts, integers) = (texts(), integers());
        for _ in 0..50_000 {
            let mut pick = |from: &[Value]| from[random.below(from.len() as u64) as usize].clone();
            let mut row = || [pick(&texts), pick(&integers), pick(&texts)];
            let (a, b) = (row(), row());
            assert_eq!(encode(&a).cmp(&encode(&b)), compare(&a, &b), "{a:?}, {b:?}");
            assert!(encode(&a).starts_with(&encode(&a[..2])));
        }
    }

    #[test]
    fn rows_share_a_key_only_if_that_is_forbidden() {
        let values = [Value::Integer(5), Value::Text("a".into())];
        let with_null = [Value::Integer(5), Value::Null];
        for (values, unique, same) in [
            (&values, true, true),
            (&values, false, false),
            (&with_null, true, false),
            (&with_null, false, false),
        ] {
            let first = entry(values, unique, 1).unwrap();
            let second = entry(values, unique, u64::MAX).unwrap();
            assert_eq!(first.0 == second.0, same);
            // Rows with the same values are in the order of their ids.
            assert!(first <= second);
            assert_eq!(row_id(&first.0, &first.1).unwrap(), 1);
            assert_eq!(row_id(&second.0, &second.1).unwrap(), u64::MAX);
        }
        assert!(matches!(row_id(&[1; 7], &[]), Err(Error::Corrupt(_))));
        assert!(matches!(row_id(&[1; 20], &[1]), Err(Error::Corrupt(_))));
    }

    #[test]
    fn the_key_after_a_prefix() {
        for (prefix, expected) in [
            (&[1, 2][..], Some(vec![1, 3])),
            (&[1, 255, 255], Some(vec![2])),
            (&[254], Some(vec![255])),
            (&[255, 255], None),
            (&[], None),
        ] {
            assert_eq!(after(prefix), expected);
        }
    }

    #[test]
    fn key_size_limit() {
        // The tag and the two zeros, and the id if it is in the key.
        for (unique, rest) in [(true, 3), (false, 11)] {
            let text = |length| [Value::Text("x".repeat(length))];
            let (key, _) = entry(&text(MAX_KEY - rest), unique, 1).unwrap();
            assert_eq!(key.len(), MAX_KEY);
            let result = entry(&text(MAX_KEY - rest + 1), unique, 1);
            assert!(matches!(result, Err(Error::Limit(_))));
        }
    }
}
