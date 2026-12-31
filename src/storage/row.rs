//! Encodes rows as bytes.
//!
//! Each value is a tag byte followed by its content: 8 bytes for an integer,
//! a `u32` length and UTF-8 bytes for text, and nothing for the rest.

use crate::error::{Error, Result};
use crate::value::Value;

const NULL: u8 = 0;
const INTEGER: u8 = 1;
const TEXT: u8 = 2;
const FALSE: u8 = 3;
const TRUE: u8 = 4;

pub fn encode(values: &[Value]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for value in values {
        match value {
            Value::Null => bytes.push(NULL),
            Value::Integer(i) => {
                bytes.push(INTEGER);
                bytes.extend(i.to_le_bytes());
            }
            Value::Text(s) => {
                let length = u32::try_from(s.len())
                    .map_err(|_| Error::Limit("a string is longer than 4 GiB".into()))?;
                bytes.push(TEXT);
                bytes.extend(length.to_le_bytes());
                bytes.extend(s.as_bytes());
            }
            Value::Boolean(false) => bytes.push(FALSE),
            Value::Boolean(true) => bytes.push(TRUE),
        }
    }
    Ok(bytes)
}

pub fn decode(mut bytes: &[u8]) -> Result<Vec<Value>> {
    let mut values = Vec::new();
    while let Some((&tag, rest)) = bytes.split_first() {
        bytes = rest;
        values.push(match tag {
            NULL => Value::Null,
            INTEGER => Value::Integer(i64::from_le_bytes(take(&mut bytes)?)),
            TEXT => {
                let length = u32::from_le_bytes(take(&mut bytes)?) as usize;
                let (text, rest) = bytes.split_at_checked(length).ok_or_else(damaged)?;
                bytes = rest;
                Value::Text(String::from_utf8(text.to_vec()).map_err(|_| damaged())?)
            }
            FALSE => Value::Boolean(false),
            TRUE => Value::Boolean(true),
            _ => return Err(damaged()),
        });
    }
    Ok(values)
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N]> {
    let (taken, rest) = bytes.split_first_chunk().ok_or_else(damaged)?;
    *bytes = rest;
    Ok(*taken)
}

fn damaged() -> Error {
    Error::corrupt("a row is damaged")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_truncation() {
        let row = vec![
            Value::Null,
            Value::Integer(i64::MIN),
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Text("héllo".into()),
        ];
        let bytes = encode(&row).unwrap();
        assert_eq!(decode(&bytes).unwrap(), row);
        for end in 0..bytes.len() {
            // Cutting between values leaves a shorter row; anywhere else is
            // an error.
            if let Ok(values) = decode(&bytes[..end]) {
                assert!(row.starts_with(&values) && values.len() < row.len());
            }
        }
        assert!(matches!(decode(&[9]), Err(Error::Corrupt(_))));
    }
}
