//! Encodes rows as bytes.
//!
//! Each value is a tag byte followed by its content: 8 bytes for an integer or a
//! real number, its scale, a length, and the lowest bytes of all digits for a
//! decimal, 4 bytes for a date, 8 for a timestamp, a `u32` length and the bytes for a
//! text or `BLOB`, and nothing for the rest.
//!
//! In a table, a large value isn't in the row itself. Its tag is followed by a
//! [`Reference`] instead. Large values are also compressed if that helps, whether
//! they are in the row or not. If a row is still too large for its tree, all that the
//! tree has is a tag and where to find the row.

use super::lz;
use crate::decimal::Decimal;
use crate::error::{Error, Result};
use crate::time::{Date, Timestamp};
use crate::value::Value;

const NULL: u8 = 0;
const INTEGER: u8 = 1;
const TEXT: u8 = 2;
const FALSE: u8 = 3;
const TRUE: u8 = 4;
const MOVED_TEXT: u8 = 5;
const COMPRESSED_TEXT: u8 = 6;
const MOVED_COMPRESSED_TEXT: u8 = 7;
const REAL: u8 = 8;
const DECIMAL: u8 = 9;
const BLOB: u8 = 10;
const MOVED_BLOB: u8 = 11;
const COMPRESSED_BLOB: u8 = 12;
const MOVED_COMPRESSED_BLOB: u8 = 13;
const DATE: u8 = 14;
const TIMESTAMP: u8 = 15;
/// Is only at the start of a row.
const MOVED_ROW: u8 = 255;

/// The most bytes that a value can have.
pub const MAX_LENGTH: usize = (1 << 30) - 1;

/// The types whose values can be large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Blob,
}

impl Kind {
    /// The value with this content.
    pub fn value(self, bytes: Vec<u8>) -> Result<Value> {
        match self {
            Kind::Text => String::from_utf8(bytes)
                .map(Value::Text)
                .map_err(|_| damaged()),
            Kind::Blob => Ok(Value::Blob(bytes.into())),
        }
    }
}

/// The kind and content of a value that can be large.
pub fn content(value: &Value) -> Option<(Kind, &[u8])> {
    match value {
        Value::Text(text) => Some((Kind::Text, text.as_bytes())),
        Value::Blob(bytes) => Some((Kind::Blob, bytes)),
        _ => None,
    }
}

/// Stands for a value that has been moved out of its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reference {
    /// Where to find it. No other value of the table ever had the same.
    pub number: u64,
    pub kind: Kind,
    pub size: Size,
}

/// How large a value is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    /// How many bytes it has.
    pub length: u32,
    /// How many are left of them, if it is compressed.
    pub compressed: Option<u32>,
}

impl Size {
    pub fn stored(self) -> u32 {
        self.compressed.unwrap_or(self.length)
    }

    /// What a reference to the value takes up in a row.
    pub fn reference(self) -> usize {
        match self.compressed {
            Some(_) => 17,
            None => 13,
        }
    }

    /// Makes the value out of what is stored.
    pub fn unpack(self, bytes: Vec<u8>) -> Result<Vec<u8>> {
        match self.compressed {
            Some(_) => lz::decompress(&bytes, self.length as usize),
            None => Ok(bytes),
        }
    }
}

/// Where in a reference the number is.
pub const NUMBER_AT: usize = 1;

/// A value in an encoded row.
pub enum Field<'b> {
    /// One without content that could be large.
    Small(Value),
    Whole(Kind, &'b [u8]),
    /// A value as it is compressed, and how many bytes it has.
    Compressed(Kind, &'b [u8], u32),
    Moved(Reference),
}

impl Field<'_> {
    /// The value, or `None` if it isn't in the row.
    fn value(self) -> Result<std::result::Result<Value, Reference>> {
        Ok(match self {
            Field::Small(value) => Ok(value),
            Field::Whole(kind, bytes) => Ok(kind.value(bytes.to_vec())?),
            Field::Compressed(kind, bytes, length) => {
                Ok(kind.value(lz::decompress(bytes, length as usize)?)?)
            }
            Field::Moved(reference) => Err(reference),
        })
    }
}

pub fn encode(values: &[Value]) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    for value in values {
        match content(value) {
            Some((kind, content)) => encode_whole(kind, content, &mut bytes)?,
            None => encode_small(value, &mut bytes),
        }
    }
    Ok(bytes)
}

/// Encodes a value that can't be large.
pub fn encode_small(value: &Value, bytes: &mut Vec<u8>) {
    match value {
        Value::Null => bytes.push(NULL),
        Value::Integer(i) => {
            bytes.push(INTEGER);
            bytes.extend(i.to_le_bytes());
        }
        Value::Real(r) => {
            bytes.push(REAL);
            bytes.extend((r + 0.0).to_le_bytes());
        }
        Value::Decimal(d) => {
            let digits = d.digits().to_le_bytes();
            // The sign bit of what stays stands for the bytes that don't.
            let rest = if d.digits() < 0 { 255 } else { 0 };
            let mut length = digits.len();
            while length > 1 && digits[length - 1] == rest && (digits[length - 2] ^ rest) < 128 {
                length -= 1;
            }
            bytes.extend([DECIMAL, d.scale(), length as u8]);
            bytes.extend(&digits[..length]);
        }
        Value::Boolean(false) => bytes.push(FALSE),
        Value::Boolean(true) => bytes.push(TRUE),
        Value::Date(date) => {
            bytes.push(DATE);
            bytes.extend(date.days().to_le_bytes());
        }
        Value::Timestamp(time) => {
            bytes.push(TIMESTAMP);
            bytes.extend(time.micros().to_le_bytes());
        }
        Value::Text(_) | Value::Blob(_) => unreachable!("these are encoded by themselves"),
    }
}

/// What a large value takes up in a row in addition to its bytes.
pub const WHOLE_HEADER: usize = 5;
/// The same for a compressed one.
pub const COMPRESSED_HEADER: usize = 9;

pub fn encode_whole(kind: Kind, content: &[u8], bytes: &mut Vec<u8>) -> Result<()> {
    let length = u32::try_from(content.len())
        .map_err(|_| Error::Limit("a value is longer than 4 GiB".into()))?;
    bytes.push(match kind {
        Kind::Text => TEXT,
        Kind::Blob => BLOB,
    });
    bytes.extend(length.to_le_bytes());
    bytes.extend(content);
    Ok(())
}

/// Encodes a value that is compressed, and had this length.
pub fn encode_compressed(kind: Kind, content: &[u8], length: u32, bytes: &mut Vec<u8>) {
    bytes.push(match kind {
        Kind::Text => COMPRESSED_TEXT,
        Kind::Blob => COMPRESSED_BLOB,
    });
    bytes.extend(length.to_le_bytes());
    bytes.extend((content.len() as u32).to_le_bytes());
    bytes.extend(content);
}

pub fn encode_reference(reference: Reference, bytes: &mut Vec<u8>) {
    let Size { length, compressed } = reference.size;
    bytes.push(match (reference.kind, compressed) {
        (Kind::Text, Some(_)) => MOVED_COMPRESSED_TEXT,
        (Kind::Text, None) => MOVED_TEXT,
        (Kind::Blob, Some(_)) => MOVED_COMPRESSED_BLOB,
        (Kind::Blob, None) => MOVED_BLOB,
    });
    bytes.extend(reference.number.to_le_bytes());
    bytes.extend(length.to_le_bytes());
    bytes.extend(compressed.map(u32::to_le_bytes).iter().flatten());
}

/// What a tree has for a row that isn't in it.
pub fn encode_moved_row(number: u64, length: u32) -> Vec<u8> {
    let mut bytes = vec![MOVED_ROW];
    bytes.extend(number.to_le_bytes());
    bytes.extend(length.to_le_bytes());
    bytes
}

/// Where a row is, if it isn't in the tree.
pub fn moved_row(bytes: &[u8]) -> Result<Option<Reference>> {
    let Some((&MOVED_ROW, mut rest)) = bytes.split_first() else {
        return Ok(None);
    };
    let reference = take_reference(Kind::Blob, &mut rest)?;
    match rest {
        [] => Ok(Some(reference)),
        _ => Err(damaged()),
    }
}

/// Takes a length and so many bytes.
fn take_content<'b>(bytes: &mut &'b [u8]) -> Result<&'b [u8]> {
    let length = u32::from_le_bytes(take(bytes)?) as usize;
    let (content, rest) = bytes.split_at_checked(length).ok_or_else(damaged)?;
    *bytes = rest;
    Ok(content)
}

fn take_compressed<'b>(kind: Kind, bytes: &mut &'b [u8]) -> Result<Field<'b>> {
    let length = u32::from_le_bytes(take(bytes)?);
    Ok(Field::Compressed(kind, take_content(bytes)?, length))
}

fn take_compressed_reference<'b>(kind: Kind, bytes: &mut &[u8]) -> Result<Field<'b>> {
    let mut reference = take_reference(kind, bytes)?;
    reference.size.compressed = Some(u32::from_le_bytes(take(bytes)?));
    Ok(Field::Moved(reference))
}

fn take_decimal(bytes: &mut &[u8]) -> Result<Decimal> {
    let [scale, length] = take(bytes)?;
    let (taken, rest) = bytes.split_at_checked(length.into()).ok_or_else(damaged)?;
    *bytes = rest;
    let last = taken.last().filter(|_| taken.len() <= 16);
    let is_negative = *last.ok_or_else(damaged)? >= 128;
    let mut digits = [if is_negative { 255 } else { 0 }; 16];
    digits[..taken.len()].copy_from_slice(taken);
    Decimal::new(i128::from_le_bytes(digits), scale).ok_or_else(damaged)
}

/// Takes the first value from the rest of an encoded row, which isn't empty.
pub fn take_field<'b>(bytes: &mut &'b [u8]) -> Result<Field<'b>> {
    let (&tag, rest) = bytes.split_first().ok_or_else(damaged)?;
    *bytes = rest;
    Ok(match tag {
        NULL => Field::Small(Value::Null),
        INTEGER => Field::Small(Value::Integer(i64::from_le_bytes(take(bytes)?))),
        REAL => Field::Small(match f64::from_le_bytes(take(bytes)?) {
            real if real.is_finite() => Value::Real(real),
            _ => return Err(damaged()),
        }),
        DECIMAL => Field::Small(Value::Decimal(take_decimal(bytes)?)),
        TEXT => Field::Whole(Kind::Text, take_content(bytes)?),
        BLOB => Field::Whole(Kind::Blob, take_content(bytes)?),
        FALSE => Field::Small(Value::Boolean(false)),
        TRUE => Field::Small(Value::Boolean(true)),
        DATE => {
            let date = Date::from_days(i32::from_le_bytes(take(bytes)?));
            Field::Small(Value::Date(date.ok_or_else(damaged)?))
        }
        TIMESTAMP => {
            let time = Timestamp::from_micros(i64::from_le_bytes(take(bytes)?));
            Field::Small(Value::Timestamp(time.ok_or_else(damaged)?))
        }
        MOVED_TEXT => Field::Moved(take_reference(Kind::Text, bytes)?),
        MOVED_BLOB => Field::Moved(take_reference(Kind::Blob, bytes)?),
        COMPRESSED_TEXT => take_compressed(Kind::Text, bytes)?,
        COMPRESSED_BLOB => take_compressed(Kind::Blob, bytes)?,
        MOVED_COMPRESSED_TEXT => take_compressed_reference(Kind::Text, bytes)?,
        MOVED_COMPRESSED_BLOB => take_compressed_reference(Kind::Blob, bytes)?,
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

/// Where to find the values of a row that aren't in it, with their places.
pub type Moved = Vec<(usize, Reference)>;

/// The values of a row, and where to find those that aren't in it.
pub type Decoded = (Vec<Value>, Moved);

/// Decodes the values of these columns. The others, and those that aren't in the
/// row, are `NULL` at first. Returns where to find the latter.
pub fn decode_some(bytes: &[u8], columns: &[bool]) -> Result<Decoded> {
    let (mut values, mut moved) = (Vec::with_capacity(columns.len()), Vec::new());
    decode_some_into(bytes, columns, &mut values, &mut moved)?;
    Ok((values, moved))
}

/// Like [`decode_some`], but puts the values into `values`, in place of what that had, and
/// adds to `moved`. If `values` had a row of the same table and columns before, as little
/// of it is written as possible.
pub fn decode_some_into(
    mut bytes: &[u8],
    columns: &[bool],
    values: &mut Vec<Value>,
    moved: &mut Moved,
) -> Result<()> {
    let mut place = 0;
    while let [tag, rest @ ..] = bytes {
        let is_wanted = columns.get(place) != Some(&false);
        // The most common ones, without the steps between that the others take.
        let value = match *tag {
            INTEGER => {
                let (number, rest) = rest.split_first_chunk().ok_or_else(damaged)?;
                bytes = rest;
                match is_wanted {
                    true => Value::Integer(i64::from_le_bytes(*number)),
                    false => Value::Null,
                }
            }
            NULL => {
                bytes = rest;
                Value::Null
            }
            TEXT if !is_wanted => {
                bytes = rest;
                take_content(&mut bytes)?;
                Value::Null
            }
            _ => {
                let field = take_field(&mut bytes)?;
                match is_wanted {
                    false => Value::Null,
                    true => field.value()?.unwrap_or_else(|reference| {
                        moved.push((place, reference));
                        Value::Null
                    }),
                }
            }
        };
        match values.get_mut(place) {
            // Most of the time, this is a column that isn't wanted.
            Some(Value::Null) if matches!(value, Value::Null) => {}
            Some(old) => *old = value,
            None => values.push(value),
        }
        place += 1;
    }
    values.truncate(place);
    Ok(())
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

fn take_reference(kind: Kind, bytes: &mut &[u8]) -> Result<Reference> {
    Ok(Reference {
        number: u64::from_le_bytes(take(bytes)?),
        kind,
        size: Size {
            length: u32::from_le_bytes(take(bytes)?),
            compressed: None,
        },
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
            Value::Real(-1.5e-300),
            Value::Decimal("-1.27".parse().unwrap()),
            Value::Decimal("1.28".parse().unwrap()),
            Value::Decimal("0.00".parse().unwrap()),
            Value::Decimal("-99999999999999999999.999999999999999999".parse().unwrap()),
            Value::Boolean(true),
            Value::Boolean(false),
            Value::Blob([0, 255, 7].into()),
            Value::Date(Date::from_days(-5).unwrap()),
            Value::Timestamp(Timestamp::from_micros(-5_000_000_000).unwrap()),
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
