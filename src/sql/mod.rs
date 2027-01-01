//! Turns SQL text into a syntax tree.

pub mod ast;
mod lexer;
mod parser;

pub use parser::parse;
#[cfg(test)]
pub use parser::parse_command;
