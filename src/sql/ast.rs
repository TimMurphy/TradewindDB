use crate::value::{DataType, Value};

/// Anything that can be executed.
#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Begin,
    Commit,
    Rollback,
    Statement(Statement),
}

/// A command that reads or changes tables.
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<Column>,
        keys: Vec<UniqueKey>,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
    },
    DropIndex {
        name: String,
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
    Update {
        table: String,
        /// Columns and their new values.
        changes: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    Delete {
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

/// A `PRIMARY KEY` or `UNIQUE`, of a column or of the whole table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniqueKey {
    pub columns: Vec<String>,
    pub primary: bool,
}

/// An expression.
///
/// `And` and `Or` hold all the terms of a chain, so the depth of a tree is
/// bounded by the parser's nesting limit however long its chains are.
///
/// `C` identifies a column: by name after parsing, and by its index in the
/// row once the names have been resolved.
#[derive(Debug, Clone, PartialEq)]
pub enum Expr<C = String> {
    Literal(Value),
    Column(C),
    Negate(Box<Expr<C>>),
    Not(Box<Expr<C>>),
    IsNull {
        operand: Box<Expr<C>>,
        negated: bool,
    },
    Compare(CompareOp, Box<Expr<C>>, Box<Expr<C>>),
    And(Vec<Expr<C>>),
    Or(Vec<Expr<C>>),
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
