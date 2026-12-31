//! TradewindDB: an embeddable SQL database engine written from scratch.

#![forbid(unsafe_code)]

mod error;
mod sql;
mod storage;
#[cfg(test)]
mod test_util;
mod value;

pub use error::{Error, Result};
pub use value::{DataType, Value};
