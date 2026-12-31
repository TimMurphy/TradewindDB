use crate::value::{DataType, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<Column>,
    },
    Insert {
        table: String,
        /// `None` if the statement has no column list.
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
    },
    Select {
        /// `None` for `*`.
        columns: Option<Vec<String>>,
        table: String,
        filter: Option<Expr>,
    },
}

/// A column definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub data_type: DataType,
    pub not_null: bool,
}

/// An expression.
///
/// `And` and `Or` hold all the terms of a chain, so the depth of a tree is
/// bounded by the parser's nesting limit however long its chains are.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Value),
    Column(String),
    Negate(Box<Expr>),
    Not(Box<Expr>),
    IsNull { operand: Box<Expr>, negated: bool },
    Compare(CompareOp, Box<Expr>, Box<Expr>),
    And(Vec<Expr>),
    Or(Vec<Expr>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompareOp {
    Eq,
    NotEq,
    Less,
    LessEq,
    Greater,
    GreaterEq,
}
