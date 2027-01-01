//! Turns SQL text into a syntax tree.

pub mod ast;
mod lexer;
mod parser;

#[cfg(test)]
pub use parser::parse_command;
pub use parser::{
    Renamed, parse, parse_condition, parse_default, parse_script, quoted, rename_in_condition,
};
