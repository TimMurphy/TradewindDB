use std::fmt;

use crate::error::{Error, Result};

/// How many parameters a statement can have.
pub const MAX_PARAMETERS: usize = 65_535;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// A keyword or identifier, in lower case.
    Word(String),
    /// A name in double quotes, in lower case.
    Name(String),
    /// Unsigned, because the sign is a separate token. The parser checks the
    /// range.
    Integer(u64),
    /// Any other unsigned number, as it is written.
    Number(String),
    Text(String),
    /// `X'00FF'`
    Blob(Vec<u8>),
    /// `?`, or `?` and a number.
    Parameter(Option<usize>),
    LeftParen,
    RightParen,
    Comma,
    Semicolon,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Concat,
    Eq,
    NotEq,
    Less,
    LessEq,
    Greater,
    GreaterEq,
    End,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let symbol = match self {
            Token::Word(w) | Token::Name(w) => return write!(f, "'{w}'"),
            Token::Integer(i) => return write!(f, "'{i}'"),
            Token::Number(number) => return write!(f, "'{number}'"),
            Token::Text(_) => "a string",
            Token::Blob(_) => "a BLOB",
            Token::Parameter(None) => "'?'",
            Token::Parameter(Some(number)) => return write!(f, "'?{number}'"),
            Token::LeftParen => "'('",
            Token::RightParen => "')'",
            Token::Comma => "','",
            Token::Semicolon => "';'",
            Token::Dot => "'.'",
            Token::Star => "'*'",
            Token::Plus => "'+'",
            Token::Minus => "'-'",
            Token::Slash => "'/'",
            Token::Percent => "'%'",
            Token::Concat => "'||'",
            Token::Eq => "'='",
            Token::NotEq => "'<>'",
            Token::Less => "'<'",
            Token::LessEq => "'<='",
            Token::Greater => "'>'",
            Token::GreaterEq => "'>='",
            Token::End => "the end of the statement",
        };
        f.write_str(symbol)
    }
}

/// Makes a syntax error that points at a byte offset in `sql`.
pub fn syntax_error(sql: &str, offset: usize, message: impl Into<String>) -> Error {
    let before = &sql[..offset];
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    Error::Syntax {
        message: message.into(),
        line: before.matches('\n').count() + 1,
        column: before[line_start..].chars().count() + 1,
    }
}

/// Splits `sql` into tokens, each with its byte offset. The last is `End`.
pub fn tokenize(sql: &str) -> Result<Vec<(Token, usize)>> {
    let bytes = sql.as_bytes();
    let mut tokens = Vec::new();
    let mut pos = 0;

    while let Some(&byte) = bytes.get(pos) {
        let start = pos;
        let next = bytes.get(pos + 1).copied();
        let (token, length) = match (byte, next) {
            (b' ' | b'\t' | b'\r' | b'\n', _) => {
                pos += 1;
                continue;
            }
            (b'-', Some(b'-')) => {
                pos = sql[pos..].find('\n').map_or(sql.len(), |i| pos + i);
                continue;
            }
            (b'(', _) => (Token::LeftParen, 1),
            (b')', _) => (Token::RightParen, 1),
            (b',', _) => (Token::Comma, 1),
            (b';', _) => (Token::Semicolon, 1),
            (b'0'..=b'9', _) | (b'.', Some(b'0'..=b'9')) => number(sql, start)?,
            (b'.', _) => (Token::Dot, 1),
            (b'*', _) => (Token::Star, 1),
            (b'+', _) => (Token::Plus, 1),
            (b'-', _) => (Token::Minus, 1),
            (b'/', _) => (Token::Slash, 1),
            (b'%', _) => (Token::Percent, 1),
            (b'|', Some(b'|')) => (Token::Concat, 2),
            (b'=', _) => (Token::Eq, 1),
            (b'!', Some(b'=')) | (b'<', Some(b'>')) => (Token::NotEq, 2),
            (b'<', Some(b'=')) => (Token::LessEq, 2),
            (b'<', _) => (Token::Less, 1),
            (b'>', Some(b'=')) => (Token::GreaterEq, 2),
            (b'>', _) => (Token::Greater, 1),
            (b'\'', _) => {
                let (text, length) = quoted(sql, start, '\'', "string")?;
                (Token::Text(text), length)
            }
            (b'"', _) => {
                let (name, length) = quoted(sql, start, '"', "name")?;
                if name.is_empty() {
                    return Err(syntax_error(sql, start, "a name can't be empty"));
                }
                (Token::Name(name.to_ascii_lowercase()), length)
            }
            (b'?', _) => parameter(sql, start)?,
            (b'x' | b'X', Some(b'\'')) => blob(sql, start)?,
            _ if is_word_byte(byte) => {
                let length = bytes[start..]
                    .iter()
                    .take_while(|b| is_word_byte(**b))
                    .count();
                let word = sql[start..start + length].to_ascii_lowercase();
                (Token::Word(word), length)
            }
            _ => {
                let c = sql[start..].chars().next().unwrap_or_default();
                return Err(syntax_error(
                    sql,
                    start,
                    format!("unexpected character {c:?}"),
                ));
            }
        };
        tokens.push((token, start));
        pos += length;
    }

    tokens.push((Token::End, sql.len()));
    Ok(tokens)
}

pub fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Reads the number at `start`: digits, maybe with a point among them or before
/// them, and maybe with an exponent. Returns the token and its length in the
/// source.
fn number(sql: &str, start: usize) -> Result<(Token, usize)> {
    let bytes = &sql.as_bytes()[start..];
    let digits = |from: usize| {
        let rest = bytes[from..].iter();
        rest.take_while(|byte| byte.is_ascii_digit()).count()
    };
    let whole = digits(0);
    let mut length = whole;
    if bytes.get(length) == Some(&b'.') && digits(length + 1) > 0 {
        length += 1 + digits(length + 1);
    }
    if let Some(b'e' | b'E') = bytes.get(length) {
        let sign = usize::from(matches!(bytes.get(length + 1), Some(b'+' | b'-')));
        let exponent = digits(length + 1 + sign);
        if exponent > 0 {
            length += 1 + sign + exponent;
        }
    }
    let rest = bytes[length..].iter();
    let rest = rest.take_while(|byte| is_word_byte(**byte)).count();
    let text = &sql[start..start + length + rest];
    if rest > 0 {
        return Err(syntax_error(sql, start, format!("invalid number '{text}'")));
    }
    if length > whole {
        return Ok((Token::Number(text.into()), length));
    }
    text.parse()
        .map(|number| (Token::Integer(number), length))
        .map_err(|_| syntax_error(sql, start, format!("integer {text} is out of range")))
}

/// Reads the parameter whose question mark is at `start`. Returns the token and
/// its length in the source.
fn parameter(sql: &str, start: usize) -> Result<(Token, usize)> {
    let rest = &sql.as_bytes()[start + 1..];
    let length = rest.iter().take_while(|b| is_word_byte(**b)).count();
    if length == 0 {
        return Ok((Token::Parameter(None), 1));
    }
    let number = &sql[start + 1..start + 1 + length];
    let is_number = number.bytes().all(|b| b.is_ascii_digit());
    match number.parse() {
        Ok(number @ 1..=MAX_PARAMETERS) if is_number => {
            Ok((Token::Parameter(Some(number)), 1 + length))
        }
        _ => Err(syntax_error(
            sql,
            start,
            format!("a parameter is '?', or '?1' to '?{MAX_PARAMETERS}', but found '?{number}'"),
        )),
    }
}

/// Reads the `X'00FF'` at `start`. Returns the token and its length in the source.
fn blob(sql: &str, start: usize) -> Result<(Token, usize)> {
    let digits = &sql[start + 2..];
    let Some(length) = digits.find('\'') else {
        return Err(syntax_error(sql, start, "BLOB is not closed"));
    };
    let pairs = digits.as_bytes()[..length].chunks(2).map(|pair| {
        let digit = |place: usize| char::from(*pair.get(place)?).to_digit(16);
        Some((digit(0)? * 16 + digit(1)?) as u8)
    });
    let bytes = pairs.collect::<Option<Vec<u8>>>().ok_or_else(|| {
        let message = "a BLOB is written as X'00FF', with two digits for each byte";
        syntax_error(sql, start, message)
    })?;
    Ok((Token::Blob(bytes), length + 3))
}

/// Reads the string or name whose opening quote is at `start`. Returns what is
/// between the quotes and the length in the source. Two quotes in a row stand for
/// one.
fn quoted(sql: &str, start: usize, quote: char, what: &str) -> Result<(String, usize)> {
    let mut text = String::new();
    let mut pos = start + 1;
    loop {
        let Some(length) = sql[pos..].find(quote) else {
            return Err(syntax_error(sql, start, format!("{what} is not closed")));
        };
        text.push_str(&sql[pos..pos + length]);
        pos += length + 1;
        if !sql[pos..].starts_with(quote) {
            return Ok((text, pos - start));
        }
        text.push(quote);
        pos += 1;
    }
}
