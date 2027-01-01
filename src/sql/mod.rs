//! Turns SQL text into a syntax tree.

pub mod ast;
mod lexer;
mod parser;

#[cfg(test)]
pub use parser::parse_command;
pub use parser::{
    MAX_DEPTH, MAX_QUERIES, MAX_TABLES, Mention, QUERY_DEPTH, Renamed, Size, TOO_DEEP, Written,
    WrittenView, parse, parse_condition, parse_default, parse_script, parse_view, quoted,
    rename_in_condition, replace_token,
};
