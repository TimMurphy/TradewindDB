//! Encodes rows as bytes.
//!
//! Each value is a tag byte followed by its content: 8 bytes for an integer,
//! a `u32` length and UTF-8 bytes for text, and nothing for the rest.
//!
//! In a table, a large value isn't in the row itself. Its tag is followed by a
//! [`Reference`] instead. If a row is still too large for its tree, all that the
//! tree has is a tag and where to find the row.

use crate::error::{Error, Result};
use crate::value::Value;

const NULL: u8 = 0;
const INTEGER: u8 = 1;
const TEXT: u8 = 2;
const FALSE: u8 = 3;
const TRUE: u8 = 4;
const MOVED_TEXT: u8 = 5;
/// Is only at the start of a row.
const MOVED_ROW: u8 = 255;

/// The most bytes that a value can have.
pub const MAX_LENGTH: usize = (1 << 30) - 1;

/// Stands for a value that has been moved out of its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reference {
    /// Where to find it. No other value of the table ever had the same.
    pub number: u64,
    /// How many bytes it has.
    pub length: u32,
}

/// What a reference takes up in a row, and where in that the number is.
pub const REFERENCE: usize = 13;
pub const NUMBER_AT: usize = 1;

/// A value in an encoded row.
pub enum Field<'b> {
    /// One without content that could be large.
    Small(Value),
    Text(&'b [u8]),
    Moved(Reference),
}

impl Field<'_> {
    /// The value, or `None` if it isn't in the row.
    fn value(self) -> Result<std::result::Result<Value, Reference>> {
        Ok(match self {
            Field::Small(value) => Ok(value),
            Field::Text(bytes) => Ok(text(bytes.to_vec())?),
            Field::Moved(reference) => Err(reference),
        })
    }
}

/// The value with this content.
pub fn text(bytes: Vec<u8>) -> Result<Value> {
    String::from_utf8(bytes)
        .map(Value::Text)
        .map_err(|_| damaged())
}

pub fn encode(values: &[Value]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for value in values {
        match value {
            Value::Text(s) => encode_text(s.as_bytes(), &mut bytes)?,
            value => encode_small(value, &mut bytes),
        }
    }
    Ok(bytes)
}

/// Encodes a value other than a text.
pub fn encode_small(value: &Value, bytes: &mut Vec<u8>) {
    match value {
        Value::Null => bytes.push(NULL),
        Value::Integer(i) => {
            bytes.push(INTEGER);
            bytes.extend(i.to_le_bytes());
        }
        Value::Boolean(false) => bytes.push(FALSE),
        Value::Boolean(true) => bytes.push(TRUE),
        Value::Text(_) => unreachable!("texts are encoded by themselves"),
    }
}

/// What a text takes up in a row in addition to its bytes.
pub const TEXT_HEADER: usize = 5;

pub fn encode_text(text: &[u8], bytes: &mut Vec<u8>) -> Result<()> {
    let length = u32::try_from(text.len())
        .map_err(|_| Error::Limit("a text is longer than 4 GiB".into()))?;
    bytes.push(TEXT);
    bytes.extend(length.to_le_bytes());
    bytes.extend(text);
    Ok(())
}

pub fn encode_reference(reference: Reference, bytes: &mut Vec<u8>) {
    bytes.push(MOVED_TEXT);
    bytes.extend(reference.number.to_le_bytes());
    bytes.extend(reference.length.to_le_bytes());
}

/// What a tree has for a row that isn't in it.
pub fn encode_moved_row(reference: Reference) -> Vec<u8> {
    let mut bytes = vec![MOVED_ROW];
    bytes.extend(reference.number.to_le_bytes());
    bytes.extend(reference.length.to_le_bytes());
    bytes
}

/// Where a row is, if it isn't in the tree.
pub fn moved_row(bytes: &[u8]) -> Result<Option<Reference>> {
    let Some((&MOVED_ROW, mut rest)) = bytes.split_first() else {
        return Ok(None);
    };
    let reference = take_reference(&mut rest)?;
    match rest {
        [] => Ok(Some(reference)),
        _ => Err(damaged()),
    }
}

/// Takes the first value from the rest of an encoded row, which isn't empty.
pub fn take_field<'b>(bytes: &mut &'b [u8]) -> Result<Field<'b>> {
    let (&tag, rest) = bytes.split_first().ok_or_else(damaged)?;
    *bytes = rest;
    Ok(match tag {
        NULL => Field::Small(Value::Null),
        INTEGER => Field::Small(Value::Integer(i64::from_le_bytes(take(bytes)?))),
        TEXT => {
            let length = u32::from_le_bytes(take(bytes)?) as usize;
            let (text, rest) = bytes.split_at_checked(length).ok_or_else(damaged)?;
            *bytes = rest;
            Field::Text(text)
        }
        FALSE => Field::Small(Value::Boolean(false)),
        TRUE => Field::Small(Value::Boolean(true)),
        MOVED_TEXT => Field::Moved(take_reference(bytes)?),
        _ => return Err(damaged()),
    })
}

/// Decodes a row that has all of its values.
pub fn decode(mut bytes: &[u8]) -> Result<Vec<Value>> {
    let mut values = Vec::new();
    while !bytes.is_empty() {
        let value = take_field(&mut bytes)?.value()?;
        values.push(value.map_err(|_| damaged())?);
    }
    Ok(values)
}

/// The values of a row, and where to find those that aren't in it.
pub type Decoded = (Vec<Value>, Vec<(usize, Reference)>);

/// Decodes the values of these columns. The others, and those that aren't in the
/// row, are `NULL` at first. Returns where to find the latter.
pub fn decode_some(mut bytes: &[u8], columns: &[bool]) -> Result<Decoded> {
    let (mut values, mut moved) = (Vec::with_capacity(columns.len()), Vec::new());
    while !bytes.is_empty() {
        let field = take_field(&mut bytes)?;
        let place = values.len();
        values.push(match columns.get(place) {
            Some(false) => Value::Null,
            _ => field.value()?.unwrap_or_else(|reference| {
                moved.push((place, reference));
                Value::Null
            }),
        });
    }
    Ok((values, moved))
}

/// The values of a row, each as it is encoded.
pub fn split(mut bytes: &[u8]) -> Result<Vec<&[u8]>> {
    let mut fields = Vec::new();
    while !bytes.is_empty() {
        let before = bytes;
        take_field(&mut bytes)?;
        fields.push(&before[..before.len() - bytes.len()]);
    }
    Ok(fields)
}

/// The numbers of all values that have been moved out of a row.
pub fn references(mut bytes: &[u8]) -> Result<Vec<Reference>> {
    let mut found = Vec::new();
    while !bytes.is_empty() {
        if let Field::Moved(reference) = take_field(&mut bytes)? {
            found.push(reference);
        }
    }
    Ok(found)
}

fn take_reference(bytes: &mut &[u8]) -> Result<Reference> {
    Ok(Reference {
        number: u64::from_le_bytes(take(bytes)?),
        length: u32::from_le_bytes(take(bytes)?),
    })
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
