use std::borrow::Cow;
use std::ops::{Range, RangeInclusive};
use std::sync::Arc;

use super::ast::{
    Action, Aggregate, Alteration, Assignments, Cast, Column, ColumnDefault, Command, CompareOp,
    Condition, Expr, From, Function, Identity, Insert, Item, JoinCondition, Joined, Kind, Name,
    NewCheck, NewForeignKey, NewRows, OnConflict, Operator, OrderBy, Rules, Select, SetOperator,
    Statement, Subquery, Summary, UniqueKey,
};
use super::lexer::{MAX_PARAMETERS, Token, is_word_byte, syntax_error, tokenize};
use crate::decimal::{Decimal, MAX_DIGITS};
use crate::error::Result;
use crate::nested::Nested;
use crate::number;
use crate::time::Field;
use crate::value::{DataType, Digits, Exact, Value};

/// How deeply expressions can nest. Parsing, evaluating and dropping an
/// expression all recurse, so this keeps them from exhausting the stack.
pub const MAX_DEPTH: usize = 100;

/// How many tables a query can join. Joins are nested in each other too.
pub const MAX_TABLES: usize = 64;

/// As how many levels of an expression a query inside of one counts. It takes up
/// more of the stack, because running it goes through all its steps.
pub const QUERY_DEPTH: usize = 10;

/// Words that can't be used as the name of a table or column.
const RESERVED: &[&str] = &[
    "and",
    "case",
    "create",
    "current_date",
    "current_timestamp",
    "default",
    "distinct",
    "false",
    "from",
    "insert",
    "into",
    "is",
    "not",
    "null",
    "or",
    "select",
    "table",
    "true",
    "values",
    "where",
];

/// Words that go on after an expression in a `SELECT`, and so can only be the name
/// of a column of the result after `AS`.
const CLAUSES: &[&str] = &[
    "except",
    "group",
    "having",
    "intersect",
    "limit",
    "offset",
    "on",
    "order",
    "returning",
    "union",
    "where",
];

/// The words that are types.
const TYPES: &[&str] = &[
    "blob",
    "boolean",
    "date",
    "decimal",
    "integer",
    "numeric",
    "real",
    "text",
    "timestamp",
];

/// Words that go on after a query in parentheses.
const AFTER_QUERY: &[&str] = &["except", "intersect", "limit", "offset", "order", "union"];

/// How many queries a statement can have once those of `WITH` are in all the
/// places where it uses them.
pub const MAX_QUERIES: usize = 1000;

pub const TOO_DEEP: &str = "the queries and expressions are nested too deeply";

/// A query that has got a name from `WITH`.
struct Named {
    name: String,
    columns: Vec<String>,
    query: Select,
    size: Size,
    /// How many tables it joins at most.
    tables: usize,
}

/// How large a query is.
#[derive(Debug, Clone, Copy, Default)]
pub struct Size {
    /// How deep its expressions and the queries inside of it are.
    pub depth: usize,
    /// How many queries it has, with itself.
    pub queries: usize,
}

impl Size {
    pub fn of(select: &Select) -> Size {
        let mut size = Size {
            depth: 0,
            queries: 1,
        };
        select.for_each_query(&mut |query| {
            if !query.is_projection() {
                size.add_query(Size::of(query));
            }
        });
        select.for_each_expr(&mut |expr| size.add_expr(expr, 0));
        size
    }

    fn add_query(&mut self, query: Size) {
        self.depth = self.depth.max(query.depth + QUERY_DEPTH);
        self.queries += query.queries;
    }

    fn add_expr(&mut self, expr: &Expr, depth: usize) {
        self.depth = self.depth.max(depth);
        if let Expr::Subquery(subquery) = expr {
            let mut size = Size::of(&subquery.query.select);
            size.depth += depth;
            self.add_query(size);
        }
        expr.for_each_child(&mut |child| self.add_expr(child, depth + 1));
    }
}

/// Words that go on after a table in `FROM`, and so can only be another name for
/// it after `AS`. Some of them are of joins that aren't supported, which would
/// otherwise be taken for other ones.
const JOIN_WORDS: &[&str] = &[
    "cross", "full", "inner", "join", "left", "natural", "on", "outer", "right", "using",
];

/// Parses exactly one command, which may end with a semicolon. Also returns how
/// many parameters it has.
pub fn parse(sql: &str) -> Result<(Command, usize)> {
    let mut parser = Parser::new(sql)?;
    let command = parser.command()?;
    parser.accept(&Token::Semicolon);
    if *parser.peek() != Token::End {
        return Err(parser.expected("the end of the statement"));
    }
    Ok((command, parser.parameters))
}

/// Parses any number of commands with semicolons between them. Also returns which
/// part of the text each is. They can't have parameters.
pub fn parse_script(sql: &str) -> Result<Vec<(Command, Range<usize>)>> {
    let mut parser = Parser::new(sql)?;
    parser.is_script = true;
    let mut commands = Vec::new();
    loop {
        while parser.accept(&Token::Semicolon) {}
        let start = parser.tokens[parser.pos].1;
        if *parser.peek() == Token::End {
            return Ok(commands);
        }
        let command = parser.command()?;
        if ![Token::Semicolon, Token::End].contains(parser.peek()) {
            return Err(parser.expected("the end of the statement"));
        }
        commands.push((command, start..parser.tokens[parser.pos].1));
    }
}

/// Parses what follows `DEFAULT` in the definition of a column.
pub fn parse_default(sql: &str) -> Result<Expr> {
    let mut parser = Parser::new(sql)?;
    let expr = parser.unary()?;
    match parser.peek() {
        Token::End => Ok(expr),
        _ => Err(parser.expected("the end of the value")),
    }
}

/// Parses the condition of a `CHECK`, without its parentheses.
pub fn parse_condition(sql: &str) -> Result<Condition> {
    let mut parser = Parser::new(sql)?;
    let condition = parser.condition()?;
    match parser.peek() {
        Token::End => Ok(condition),
        _ => Err(parser.expected("the end of the condition")),
    }
}

/// Something that gets another name.
#[derive(Clone, Copy)]
pub enum Renamed {
    Table,
    Column,
}

/// Puts a new name in such a condition, which is only about one table.
pub fn rename_in_condition(sql: &str, what: Renamed, old: &str, new: &str) -> Result<Condition> {
    let mut parser = Parser::new(sql)?;
    parser.condition()?;
    let mut renamed = sql.to_string();
    for &(table, column) in parser.columns_at.iter().rev() {
        let place = match what {
            Renamed::Table => table,
            Renamed::Column => Some(column),
        };
        if let Some(place) = place
            && let (Token::Word(name) | Token::Name(name), start) = &parser.tokens[place]
            && name == old
        {
            let end = start + parser.token(place).len();
            replace_token(&mut renamed, *start..end, &quoted(new));
        }
    }
    parse_condition(&renamed)
}

/// Puts something else in the place of a token, apart from what is next to it.
pub fn replace_token(sql: &mut String, at: Range<usize>, new: &str) {
    // There can be a word right before or after quotes.
    let is_apart = |byte: Option<&u8>| !byte.is_some_and(|&byte| is_word_byte(byte));
    let bytes = sql.as_bytes();
    let before = is_apart(at.start.checked_sub(1).and_then(|place| bytes.get(place)));
    let after = is_apart(bytes.get(at.end));
    let space = |is_apart: bool| if is_apart { "" } else { " " };
    let new = format!("{}{new}{}", space(before), space(after));
    sql.replace_range(at, &new);
}

/// How the query of a view uses a table.
#[derive(Debug)]
pub struct Written {
    pub name: String,
    /// What the query calls it.
    pub alias: String,
    /// Where this is in the SQL, with the other names of its columns.
    pub at: Range<usize>,
}

/// A name that `WITH` gives, in the SQL of a view.
#[derive(Debug)]
pub struct Mention {
    pub name: String,
    pub at: Range<usize>,
    /// Whether a query reads it here under this same name.
    pub is_read: bool,
}

/// The query of a view, and what has to be known to change its SQL.
#[derive(Debug)]
pub struct WrittenView {
    pub select: Select,
    /// The tables that it reads, in their order.
    pub tables: Vec<Written>,
    /// Where it has names from `WITH`.
    pub mentions: Vec<Mention>,
    /// The expressions that are also the names of their columns.
    pub unnamed: Vec<Range<usize>>,
}

/// Finds what a query is to read in place of a table. It also gets the other names of
/// the columns.
type Find<'a> = dyn FnMut(&str, &[String]) -> Result<From> + 'a;

/// Parses the query of a view.
pub fn parse_view(sql: &str, find: &mut Find) -> Result<WrittenView> {
    let mut parser = Parser::new(sql)?;
    parser.find = Some(find);
    let select = parser.query()?;
    match parser.peek() {
        Token::End => Ok(WrittenView {
            select,
            tables: parser.written,
            mentions: parser.mentions,
            unnamed: parser.unnamed,
        }),
        _ => Err(parser.expected("the end of the query")),
    }
}

/// A name as it has to be written in a statement, in quotes if necessary.
pub fn quoted(name: &str) -> Cow<'_, str> {
    let is_plain = name.starts_with(|c: char| c == '_' || c.is_ascii_lowercase())
        && name.bytes().all(is_word_byte)
        && !RESERVED.contains(&name);
    match is_plain {
        true => name.into(),
        false => format!("\"{}\"", name.replace('"', "\"\"")).into(),
    }
}

/// Like [`parse`], for tests without parameters.
#[cfg(test)]
pub fn parse_command(sql: &str) -> Result<Command> {
    parse(sql).map(|(command, _)| command)
}

struct Parser<'a> {
    sql: &'a str,
    /// Always ends with `Token::End`, which is never consumed.
    tokens: Vec<(Token, usize)>,
    pos: usize,
    depth: usize,
    /// Whether this place is in a query.
    is_nested: bool,
    /// Whether the next query is one in `FROM`.
    is_in_from: bool,
    /// How many tables there are so far in the queries that this place is in.
    tables: usize,
    /// The most that there were in one of the queries next to each other.
    most_tables: usize,
    /// The queries that `WITH` has given names to, as far as they can be used
    /// here.
    names: Vec<Named>,
    /// How many queries were added by using these.
    queries: usize,
    /// How many values the program has to give, as far as is known.
    parameters: usize,
    /// Whether the parameters have numbers, once there is one.
    numbered: Option<bool>,
    is_script: bool,
    /// Whether the command uses the current time.
    uses_time: bool,
    /// The tokens that are names of columns, each with that of its table's name.
    columns_at: Vec<(Option<usize>, usize)>,
    /// Only for the query of a view.
    find: Option<&'a mut Find<'a>>,
    /// The tables that have been found with it.
    written: Vec<Written>,
    mentions: Vec<Mention>,
    unnamed: Vec<Range<usize>>,
}

impl<'a> Parser<'a> {
    fn new(sql: &'a str) -> Result<Parser<'a>> {
        Ok(Parser {
            sql,
            tokens: tokenize(sql)?,
            pos: 0,
            depth: 0,
            is_nested: false,
            is_in_from: false,
            tables: 0,
            most_tables: 0,
            names: Vec::new(),
            queries: 0,
            parameters: 0,
            numbered: None,
            is_script: false,
            uses_time: false,
            columns_at: Vec::new(),
            find: None,
            written: Vec::new(),
            mentions: Vec::new(),
            unnamed: Vec::new(),
        })
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.pos].0
    }

    fn advance(&mut self) {
        if *self.peek() != Token::End {
            self.pos += 1;
        }
    }

    fn accept(&mut self, token: &Token) -> bool {
        let found = self.peek() == token;
        if found {
            self.advance();
        }
        found
    }

    fn expect(&mut self, token: &Token) -> Result<()> {
        if self.accept(token) {
            Ok(())
        } else {
            Err(self.expected(&token.to_string()))
        }
    }

    fn accept_word(&mut self, word: &str) -> bool {
        let found = matches!(self.peek(), Token::Word(w) if w == word);
        if found {
            self.advance();
        }
        found
    }

    fn expect_word(&mut self, word: &str) -> Result<()> {
        if self.accept_word(word) {
            Ok(())
        } else {
            Err(self.expected(&word.to_ascii_uppercase()))
        }
    }

    /// An error at the current token.
    fn error(&self, message: impl Into<String>) -> crate::Error {
        syntax_error(self.sql, self.tokens[self.pos].1, message)
    }

    fn expected(&self, what: &str) -> crate::Error {
        self.error(format!("expected {what}, found {}", self.peek()))
    }

    fn identifier(&mut self, what: &str) -> Result<String> {
        match self.peek() {
            Token::Word(w) | Token::Name(w) if self.is_name(&[]) => {
                let name = w.clone();
                self.advance();
                Ok(name)
            }
            _ => Err(self.expected(what)),
        }
    }

    /// Whether the current token is a name, and none of these words.
    fn is_name(&self, others: &[&[&str]]) -> bool {
        match self.peek() {
            Token::Name(_) => true,
            Token::Word(w) => {
                let w = &&w[..];
                !RESERVED.contains(w) && !others.iter().any(|words| words.contains(w))
            }
            _ => false,
        }
    }

    /// Parses one or more items separated by commas.
    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let mut items = vec![item(self)?];
        while self.accept(&Token::Comma) {
            items.push(item(self)?);
        }
        Ok(items)
    }

    fn parenthesized_list<T>(
        &mut self,
        item: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        self.expect(&Token::LeftParen)?;
        let items = self.list(item)?;
        self.expect(&Token::RightParen)?;
        Ok(items)
    }

    fn command(&mut self) -> Result<Command> {
        self.queries = 0;
        self.uses_time = false;
        for (word, command) in [
            ("begin", Command::Begin),
            ("commit", Command::Commit),
            ("rollback", Command::Rollback),
        ] {
            if self.accept_word(word) {
                self.accept_word("transaction");
                return Ok(command);
            }
        }
        let statement = self.statement()?;
        Ok(match self.uses_time {
            true => Command::Timed(statement),
            false => Command::Statement(statement),
        })
    }

    fn statement(&mut self) -> Result<Statement> {
        if self.accept_word("create") {
            if self.accept_word("table") {
                self.create_table()
            } else if self.accept_word("unique") {
                self.expect_word("index")?;
                self.create_index(true)
            } else if self.accept_word("index") {
                self.create_index(false)
            } else if self.accept_word("view") {
                self.create_view()
            } else {
                Err(self.expected("TABLE, INDEX or VIEW"))
            }
        } else if self.accept_word("drop") {
            if self.accept_word("table") {
                let if_exists = self.if_exists()?;
                let name = self.identifier("a table name")?;
                Ok(Statement::DropTable { name, if_exists })
            } else if self.accept_word("index") {
                let if_exists = self.if_exists()?;
                let name = self.identifier("an index name")?;
                Ok(Statement::DropIndex { name, if_exists })
            } else if self.accept_word("view") {
                let if_exists = self.if_exists()?;
                let name = self.identifier("a view name")?;
                Ok(Statement::DropView { name, if_exists })
            } else {
                Err(self.expected("TABLE, INDEX or VIEW"))
            }
        } else if self.accept_word("alter") {
            if self.accept_word("table") {
                self.alter_table()
            } else if self.accept_word("index") {
                let name = self.identifier("an index name")?;
                self.expect_word("rename")?;
                self.expect_word("to")?;
                let new_name = self.identifier("an index name")?;
                Ok(Statement::AlterIndex { name, new_name })
            } else {
                Err(self.expected("TABLE or INDEX"))
            }
        } else if self.accept_word("reindex") {
            let is_table = self.accept_word("table");
            if !is_table && !self.accept_word("index") {
                return Err(self.expected("TABLE or INDEX"));
            }
            let name = self.identifier(match is_table {
                true => "a table name",
                false => "an index name",
            })?;
            Ok(Statement::Reindex { name, is_table })
        } else if self.is_word(&["with"]) {
            self.named_queries()?;
            if !self.is_query_or_change() {
                return Err(self.expected("SELECT, INSERT, UPDATE or DELETE"));
            }
            let statement = self.statement();
            self.names.clear();
            statement
        } else if self.accept_word("insert") {
            self.insert()
        } else if self.is_word(&["select"]) || *self.peek() == Token::LeftParen {
            self.query()
                .map(|select| Statement::Select(Box::new(select)))
        } else if self.accept_word("update") {
            self.update()
        } else if self.accept_word("delete") {
            self.delete()
        } else if self.accept_word("explain") {
            if !self.is_query_or_change() && !self.is_word(&["with"]) {
                return Err(self.expected("SELECT, INSERT, UPDATE or DELETE"));
            }
            self.statement()
                .map(|statement| Statement::Explain(Box::new(statement)))
        } else {
            Err(self.expected("a statement such as CREATE, INSERT, SELECT or BEGIN"))
        }
    }

    fn is_word(&self, words: &[&str]) -> bool {
        matches!(self.peek(), Token::Word(w) if words.contains(&&w[..]))
    }

    fn is_query_or_change(&self) -> bool {
        *self.peek() == Token::LeftParen || self.is_word(&["select", "insert", "update", "delete"])
    }

    /// Whether the token after the current one is this word.
    fn next_is_word(&self, word: &str) -> bool {
        matches!(self.tokens.get(self.pos + 1), Some((Token::Word(w), _)) if w == word)
    }

    /// Parses `IF EXISTS`, if it is there. A name can also be `if`.
    fn if_exists(&mut self) -> Result<bool> {
        let found = self.is_word(&["if"]) && self.next_is_word("exists");
        if found {
            self.advance();
            self.advance();
        }
        Ok(found)
    }

    /// Parses `IF NOT EXISTS`, if it is there.
    fn if_missing(&mut self) -> Result<bool> {
        let found = self.is_word(&["if"]) && self.next_is_word("not");
        if found {
            self.advance();
            self.advance();
            self.expect_word("exists")?;
        }
        Ok(found)
    }

    fn create_index(&mut self, unique: bool) -> Result<Statement> {
        let if_missing = self.if_missing()?;
        let name = self.identifier("an index name")?;
        self.expect_word("on")?;
        let table = self.identifier("a table name")?;
        let columns = self.parenthesized_list(|p| p.identifier("a column name"))?;
        Ok(Statement::CreateIndex {
            name,
            table,
            columns,
            unique,
            if_missing,
        })
    }

    fn create_view(&mut self) -> Result<Statement> {
        let if_missing = self.if_missing()?;
        let name = self.identifier("a view name")?;
        self.expect_word("as")?;
        let start = self.pos;
        self.query()?;
        self.check_no_parameters(start)?;
        // It gets the time whenever it runs.
        self.uses_time = false;
        Ok(Statement::CreateView {
            name,
            sql: self.text(start, self.pos),
            if_missing,
        })
    }

    fn create_table(&mut self) -> Result<Statement> {
        let if_missing = self.if_missing()?;
        let name = self.identifier("a table name")?;
        let (mut columns, mut rules) = (Vec::new(), Rules::default());
        self.parenthesized_list(|p| {
            // These words can also be names of columns, but then a type follows.
            let next = p.tokens.get(p.pos + 1).map(|(token, _)| token);
            let primary = p.next_is_word("key");
            let is_key = match p.peek() {
                Token::Word(w) if w == "primary" => primary,
                Token::Word(w) if w == "unique" => next == Some(&Token::LeftParen),
                _ => false,
            };
            if is_key && !columns.is_empty() {
                p.advance();
                if primary {
                    p.advance();
                }
                let columns = p.parenthesized_list(|p| p.identifier("a column name"))?;
                rules.keys.push(UniqueKey { columns, primary });
            } else if p.is_rule() && !columns.is_empty() {
                p.rule(None, &mut rules)?;
            } else {
                columns.push(p.column(&mut rules)?);
            }
            Ok(())
        })?;
        Ok(Statement::CreateTable {
            name,
            columns,
            rules,
            if_missing,
        })
    }

    /// Whether this is a `CHECK` or foreign key of a table, rather than a column with
    /// such a name, which has a type after it.
    fn is_rule(&self) -> bool {
        let next = self.tokens.get(self.pos + 1).map(|(token, _)| token);
        let after = self.tokens.get(self.pos + 2).map(|(token, _)| token);
        match self.peek() {
            Token::Word(w) if w == "check" => next == Some(&Token::LeftParen),
            Token::Word(w) if w == "foreign" => self.next_is_word("key"),
            Token::Word(w) if w == "constraint" => {
                matches!(after, Some(Token::Word(w)) if w == "check" || w == "foreign")
                    && !matches!(next, Some(Token::Word(w)) if TYPES.contains(&&w[..]))
            }
            _ => false,
        }
    }

    fn alter_table(&mut self) -> Result<Statement> {
        let name = self.identifier("a table name")?;
        let change = if self.accept_word("rename") {
            if self.accept_word("to") {
                Alteration::Rename(self.identifier("a table name")?)
            } else {
                self.accept_word("column");
                let column = self.identifier("a column name")?;
                self.expect_word("to")?;
                Alteration::RenameColumn(column, self.identifier("a column name")?)
            }
        } else if self.accept_word("add") {
            let mut rules = Rules::default();
            if self.is_rule() {
                self.rule(None, &mut rules)?;
                Alteration::AddRule(rules)
            } else {
                self.accept_word("column");
                Alteration::AddColumn(self.column(&mut rules)?, rules)
            }
        } else if self.accept_word("drop") {
            let next = self.tokens.get(self.pos + 1).map(|(token, _)| token);
            let has_name = matches!(next, Some(Token::Word(_) | Token::Name(_)));
            if has_name && self.accept_word("constraint") {
                Alteration::DropRule(self.identifier("the name of a rule")?)
            } else {
                self.accept_word("column");
                Alteration::DropColumn(self.identifier("a column name")?)
            }
        } else {
            return Err(self.expected("RENAME, ADD or DROP"));
        };
        Ok(Statement::AlterTable { name, change })
    }

    /// Parses a `CHECK` or foreign key, maybe with a name, and adds it to `rules`.
    /// `column` is the one that it is written after.
    fn rule(&mut self, column: Option<&str>, rules: &mut Rules) -> Result<()> {
        let name = match self.accept_word("constraint") {
            true => Some(self.identifier("a name for the rule")?),
            false => None,
        };
        if self.accept_word("check") {
            self.expect(&Token::LeftParen)?;
            let condition = self.condition()?;
            self.expect(&Token::RightParen)?;
            rules.checks.push(NewCheck { name, condition });
            return Ok(());
        }
        let columns = match column {
            Some(column) if self.accept_word("references") => vec![column.to_string()],
            None if self.accept_word("foreign") => {
                self.expect_word("key")?;
                let columns = self.parenthesized_list(|p| p.identifier("a column name"))?;
                self.expect_word("references")?;
                columns
            }
            Some(_) => return Err(self.expected("CHECK or REFERENCES")),
            None => return Err(self.expected("CHECK or FOREIGN KEY")),
        };
        let table = self.identifier("a table name")?;
        let others = match *self.peek() == Token::LeftParen {
            true => Some(self.parenthesized_list(|p| p.identifier("a column name"))?),
            false => None,
        };
        let (mut on_delete, mut on_update) = (None, None);
        while self.accept_word("on") {
            if on_delete.is_none() && self.accept_word("delete") {
                on_delete = Some(self.action()?);
            } else if on_update.is_none() && self.accept_word("update") {
                on_update = Some(self.action()?);
            } else {
                return Err(self.expected("DELETE or UPDATE, each once"));
            }
        }
        rules.foreign_keys.push(NewForeignKey {
            name,
            columns,
            table,
            others,
            on_delete: on_delete.unwrap_or_default(),
            on_update: on_update.unwrap_or_default(),
        });
        Ok(())
    }

    /// Parses what a foreign key does when what it refers to goes.
    fn action(&mut self) -> Result<Action> {
        for (action, name) in Action::ALL {
            let name = name.to_ascii_lowercase();
            let (first, second) = match name.split_once(' ') {
                Some((first, second)) => (first, Some(second)),
                None => (&name[..], None),
            };
            if self.is_word(&[first]) && second.is_none_or(|second| self.next_is_word(second)) {
                self.advance();
                if second.is_some() {
                    self.advance();
                }
                return Ok(action);
            }
        }
        Err(self.expected("NO ACTION, RESTRICT, CASCADE, SET NULL or SET DEFAULT"))
    }

    fn condition(&mut self) -> Result<Condition> {
        let start = self.pos;
        let expr = self.expr()?;
        self.check_no_parameters(start)?;
        Ok(Condition {
            expr,
            sql: self.text(start, self.pos),
        })
    }

    /// Makes sure that what has been parsed since `start` can be kept.
    fn check_no_parameters(&mut self, start: usize) -> Result<()> {
        if self.numbered.is_some() {
            self.pos = start;
            return Err(self.error("a definition can't have parameters"));
        }
        Ok(())
    }

    /// Parses a column. Adds what it asks of the rows to `rules`.
    fn column(&mut self, rules: &mut Rules) -> Result<Column> {
        let name = self.identifier("a column name")?;
        let data_type = self.data_type()?;
        let (mut not_null, mut has_key, mut default) = (false, false, None);
        let mut identity = None;
        loop {
            if default.is_none() && identity.is_none() && self.accept_word("generated") {
                if data_type != DataType::Integer {
                    return Err(self.error("only an INTEGER can be GENERATED AS IDENTITY"));
                }
                identity = if self.accept_word("always") {
                    Some(Identity::Always)
                } else if self.accept_word("by") {
                    self.expect_word("default")?;
                    Some(Identity::ByDefault)
                } else {
                    return Err(self.expected("ALWAYS or BY DEFAULT"));
                };
                self.expect_word("as")?;
                self.expect_word("identity")?;
                if self.accept(&Token::LeftParen) {
                    self.expect_word("start")?;
                    self.expect_word("with")?;
                    rules.last_number = Some(self.first_number()?);
                    self.expect(&Token::RightParen)?;
                }
                continue;
            }
            if default.is_none() && identity.is_none() && self.accept_word("default") {
                let start = self.pos;
                let expr = self.unary()?;
                self.check_no_parameters(start)?;
                default = Some(ColumnDefault {
                    expr,
                    sql: self.text(start, self.pos),
                });
                continue;
            }
            if !not_null && self.accept_word("not") {
                self.expect_word("null")?;
                not_null = true;
                continue;
            }
            if self.is_word(&["check", "constraint", "references"]) {
                self.rule(Some(&name), rules)?;
                continue;
            }
            let primary = !has_key && self.accept_word("primary");
            if primary {
                self.expect_word("key")?;
            } else if has_key || !self.accept_word("unique") {
                break;
            }
            has_key = true;
            rules.keys.push(UniqueKey {
                columns: vec![name.clone()],
                primary,
            });
        }
        Ok(Column {
            name,
            data_type,
            not_null: not_null || identity.is_some(),
            default,
            identity,
            added: None,
        })
    }

    /// Parses the first number for the rows of a table, and returns the one before. It can be
    /// one too large, which says that there are none left.
    fn first_number(&mut self) -> Result<i64> {
        if let Token::Integer(first @ 1..) = *self.peek()
            && let Ok(last) = i64::try_from(first - 1)
        {
            self.advance();
            return Ok(last);
        }
        Err(self.expected("a number from 1 on"))
    }

    fn data_type(&mut self) -> Result<DataType> {
        for (name, data_type) in [
            ("integer", DataType::Integer),
            ("real", DataType::Real),
            ("text", DataType::Text),
            ("blob", DataType::Blob),
            ("boolean", DataType::Boolean),
            ("date", DataType::Date),
            ("timestamp", DataType::Timestamp),
        ] {
            if self.accept_word(name) {
                return Ok(data_type);
            }
        }
        if self.accept_word("decimal") || self.accept_word("numeric") {
            return self.digits().map(|digits| DataType::Decimal(Some(digits)));
        }
        Err(self.expected("a type, such as INTEGER or TEXT"))
    }

    /// The limits of a `DECIMAL`, as in `(10, 2)`.
    fn digits(&mut self) -> Result<Digits> {
        let mut digits = Digits {
            precision: MAX_DIGITS,
            scale: 0,
        };
        if self.accept(&Token::LeftParen) {
            digits.precision = self.digit_count(1..=MAX_DIGITS, "the number of digits")?;
            if self.accept(&Token::Comma) {
                let range = 0..=digits.precision;
                digits.scale = self.digit_count(range, "the number of digits after the point")?;
            }
            self.expect(&Token::RightParen)?;
        }
        Ok(digits)
    }

    fn digit_count(&mut self, range: RangeInclusive<u8>, what: &str) -> Result<u8> {
        let count = match self.peek() {
            Token::Integer(count) => u8::try_from(*count).ok(),
            _ => None,
        };
        let count = count.filter(|count| range.contains(count)).ok_or_else(|| {
            let (least, most) = (range.start(), range.end());
            self.expected(&format!("{what}, from {least} to {most}"))
        })?;
        self.advance();
        Ok(count)
    }

    fn insert(&mut self) -> Result<Statement> {
        self.expect_word("into")?;
        let table = self.identifier("a table name")?;
        let mut columns = if *self.peek() == Token::LeftParen && !self.is_subquery(0) {
            Some(self.parenthesized_list(|p| p.identifier("a column name"))?)
        } else {
            None
        };
        let overriding = self.accept_word("overriding");
        if overriding {
            for word in ["system", "value"] {
                self.expect_word(word)?;
            }
        }
        let rows = if self.is_word(&["select", "with"]) || *self.peek() == Token::LeftParen {
            NewRows::Query(Box::new(self.query()?))
        } else if self.accept_word("values") {
            NewRows::Values(self.list(|p| p.parenthesized_list(Self::new_value))?)
        } else if columns.is_none() && self.accept_word("default") {
            self.expect_word("values")?;
            columns = Some(Vec::new());
            NewRows::Values(vec![Vec::new()])
        } else {
            return Err(self.expected("VALUES or SELECT"));
        };
        Ok(Statement::Insert(Insert {
            table,
            columns,
            rows,
            overriding,
            conflict: self.on_conflict()?.map(Box::new),
            now: None,
            returning: self.returning()?,
        }))
    }

    /// Parses `ON CONFLICT ...`, if it is there.
    fn on_conflict(&mut self) -> Result<Option<OnConflict>> {
        if !self.accept_word("on") {
            return Ok(None);
        }
        self.expect_word("conflict")?;
        let columns = match *self.peek() == Token::LeftParen {
            true => Some(self.parenthesized_list(|p| p.identifier("a column name"))?),
            false => None,
        };
        self.expect_word("do")?;
        if self.accept_word("nothing") {
            return Ok(Some(OnConflict {
                columns,
                update: None,
            }));
        }
        if columns.is_none() {
            return Err(self.error(
                "DO UPDATE needs the columns of a key, as in ON CONFLICT (id) DO UPDATE SET ...",
            ));
        }
        if !self.accept_word("update") {
            return Err(self.expected("NOTHING or UPDATE"));
        }
        let update = Some(Assignments {
            changes: self.assignments()?,
            filter: self.filter()?,
        });
        Ok(Some(OnConflict { columns, update }))
    }

    /// Parses `SET column = value, ...`.
    fn assignments(&mut self) -> Result<Vec<(String, Expr)>> {
        self.expect_word("set")?;
        self.list(|p| {
            let column = p.identifier("a column name")?;
            p.expect(&Token::Eq)?;
            Ok((column, p.new_value()?))
        })
    }

    /// Parses a value for a column.
    fn new_value(&mut self) -> Result<Expr> {
        match self.accept_word("default") {
            true => Ok(Expr::Default),
            false => self.expr(),
        }
    }

    /// Parses a query, with everything that can be around a `SELECT`.
    fn query(&mut self) -> Result<Select> {
        let depth = self.depth;
        if self.is_nested {
            self.depth += QUERY_DEPTH;
        }
        let is_in_from = std::mem::take(&mut self.is_in_from);
        let most = MAX_DEPTH + if is_in_from { QUERY_DEPTH } else { 0 };
        if self.depth > most {
            return Err(self.error(TOO_DEEP));
        }
        let is_nested = std::mem::replace(&mut self.is_nested, true);
        let names = self.names.len();
        let select = self.named_queries().and_then(|()| self.combined());
        self.names.truncate(names);
        if self.depth > MAX_DEPTH && select.as_ref().is_ok_and(|select| !select.is_projection()) {
            return Err(self.error(TOO_DEEP));
        }
        (self.is_nested, self.depth) = (is_nested, depth);
        select
    }

    /// Parses `WITH` and what it gives names to, if that is there. Until they go
    /// out of sight, these names stand for the queries themselves.
    fn named_queries(&mut self) -> Result<()> {
        if !self.accept_word("with") {
            return Ok(());
        }
        loop {
            let name = self.identifier("a name for the query")?;
            self.mention(self.pos - 1, &name, false);
            let columns = match *self.peek() == Token::LeftParen {
                true => self.parenthesized_list(|p| p.identifier("a column name"))?,
                false => Vec::new(),
            };
            self.expect_word("as")?;
            let tables = std::mem::take(&mut self.tables);
            let query = self.subquery()?;
            let named = Named {
                name,
                columns,
                tables: std::mem::replace(&mut self.tables, tables),
                size: Size::of(&query),
                query,
            };
            self.names.push(named);
            if !self.accept(&Token::Comma) {
                return Ok(());
            }
        }
    }

    /// Parses queries with `UNION` or `EXCEPT` between them, or a single one.
    fn combined(&mut self) -> Result<Select> {
        let (mut select, mut is_closed) = self.intersection()?;
        loop {
            let operator = if self.accept_word("union") {
                match self.accept_word("all") {
                    true => SetOperator::UnionAll,
                    false => SetOperator::Union,
                }
            } else if self.accept_word("except") {
                SetOperator::Except
            } else {
                break;
            };
            let (second, _) = self.intersection()?;
            select = self.combine(operator, select, second)?;
            is_closed = false;
        }
        let is_next = |word: &str| matches!(self.peek(), Token::Word(w) if w == word);
        if is_closed && ["order", "limit", "offset"].into_iter().any(is_next) {
            // The query in parentheses can have its own ones already.
            select = self.combine_one(select)?;
        }
        self.order_and_limit(&mut select)?;
        Ok(select)
    }

    /// Parses queries with `INTERSECT` between them, which comes before the
    /// others. Returns whether the result is one in parentheses.
    fn intersection(&mut self) -> Result<(Select, bool)> {
        let (mut select, mut is_closed) = self.operand()?;
        while self.accept_word("intersect") {
            let (second, _) = self.operand()?;
            select = self.combine(SetOperator::Intersect, select, second)?;
            is_closed = false;
        }
        Ok((select, is_closed))
    }

    fn operand(&mut self) -> Result<(Select, bool)> {
        // Queries next to each other don't run at the same time.
        let tables = self.tables;
        let (select, is_closed) = match *self.peek() == Token::LeftParen {
            true => (self.subquery()?, true),
            false => {
                self.expect_word("select")?;
                (self.select()?, false)
            }
        };
        self.most_tables = self.most_tables.max(self.tables);
        self.tables = tables;
        Ok((select, is_closed))
    }

    fn combine(&self, operator: SetOperator, first: Select, second: Select) -> Result<Select> {
        self.check_depth(&second)?;
        let select = Select::combine(operator, first, second);
        // If there are more, the first ones have been checked already.
        if let Some(From::Combined(_, queries)) = select.tables.first().map(|t| &t.table)
            && queries.len() == 2
        {
            self.check_depth(&queries[0])?;
        }
        Ok(select)
    }

    /// Checks whether a query can be inside of another one.
    fn check_depth(&self, select: &Select) -> Result<()> {
        if self.depth + QUERY_DEPTH + Size::of(select).depth > MAX_DEPTH {
            return Err(self.error(TOO_DEEP));
        }
        Ok(())
    }

    fn combine_one(&self, select: Select) -> Result<Select> {
        self.check_depth(&select)?;
        Ok(Select::around(From::Query(Box::new(select))))
    }

    /// Whether a query in parentheses comes next. If there are several
    /// parentheses, what is after the inner ones decides whether they are part of
    /// an expression.
    fn is_subquery(&self, place: usize) -> bool {
        let start = self.pos + place;
        let token = |pos: usize| self.tokens.get(pos).map(|(token, _)| token);
        let is_word = |pos: usize, words: &[&str]| {
            matches!(token(pos), Some(Token::Word(w))
            if words.contains(&&w[..]))
        };
        let others = self.tokens.iter().skip(start);
        let count = others
            .take_while(|(token, _)| *token == Token::LeftParen)
            .count();
        let first = start + count;
        let is_with = is_word(first, &["with"])
            && matches!(token(first + 1), Some(Token::Word(_) | Token::Name(_)))
            && (is_word(first + 2, &["as"]) || token(first + 2) == Some(&Token::LeftParen));
        if count == 0 || !is_with && !is_word(first, &["select"]) {
            return false;
        }
        // Looks at what is after the end of each of the inner parentheses.
        let (mut open, mut pos, mut still_open) = (count, first, count);
        while open > 1 {
            match token(pos) {
                Some(Token::LeftParen) => open += 1,
                Some(Token::RightParen) => {
                    open -= 1;
                    let goes_on =
                        token(pos + 1) == Some(&Token::RightParen) || is_word(pos + 1, AFTER_QUERY);
                    if open < still_open && !goes_on {
                        return false;
                    }
                    still_open = still_open.min(open);
                }
                None | Some(Token::End) => return false,
                _ => {}
            }
            pos += 1;
        }
        true
    }

    fn subquery(&mut self) -> Result<Select> {
        self.expect(&Token::LeftParen)?;
        let outside = std::mem::replace(&mut self.most_tables, self.tables);
        let select = self.query()?;
        self.tables = std::mem::replace(&mut self.most_tables, outside);
        self.expect(&Token::RightParen)?;
        Ok(select)
    }

    fn subquery_expr(&mut self, kind: Kind, operand: Option<Expr>) -> Result<Expr> {
        let tables = self.tables;
        let select = self.subquery()?;
        // Unlike one in `FROM`, it isn't a part of the joins around it.
        self.tables = tables;
        Ok(Expr::Subquery(Box::new(Subquery {
            kind,
            operand,
            query: Arc::new(Nested::new(select)),
            outer: Vec::new(),
            as_real: false,
        })))
    }

    /// Parses what follows `SELECT`, up to `ORDER BY`.
    fn select(&mut self) -> Result<Select> {
        let distinct = self.accept_word("distinct");
        let items = self.list(Self::item)?;
        let mut tables = Vec::new();
        if self.accept_word("from") {
            tables = self.tables()?;
        } else if matches!(self.peek(), Token::Word(w) if !CLAUSES.contains(&&w[..]))
            || matches!(self.peek(), Token::Name(_))
        {
            // More likely a mistake in FROM than in what can follow here.
            return Err(self.expected("FROM"));
        }
        for joined in &tables {
            let is_it = |item: &Item| match item {
                Item::All(name) => name.as_ref().is_none_or(|name| *name == joined.name),
                Item::Expr(..) => false,
            };
            if let From::Listed(listed) = &joined.table
                && items.iter().any(is_it)
            {
                listed.set_all_read();
            }
        }
        let filter = self.filter()?;
        let mut group = Vec::new();
        if self.accept_word("group") {
            self.expect_word("by")?;
            group = self.list(|p| p.key("GROUP BY"))?;
        }
        let group_filter = match self.accept_word("having") {
            true => Some(self.expr()?),
            false => None,
        };
        Ok(Select {
            distinct,
            items,
            tables,
            filter,
            group,
            group_filter,
            order: Vec::new(),
            limit: None,
            offset: None,
        })
    }

    fn order_and_limit(&mut self, select: &mut Select) -> Result<()> {
        if self.accept_word("order") {
            self.expect_word("by")?;
            select.order = self.list(|p| {
                let expr = p.key("ORDER BY")?;
                let descending = p.accept_word("desc");
                if !descending {
                    p.accept_word("asc");
                }
                Ok(OrderBy { expr, descending })
            })?;
        }
        // These two can be the other way round.
        loop {
            if select.limit.is_none() && self.accept_word("limit") {
                select.limit = Some(self.expr()?);
            } else if select.offset.is_none() && self.accept_word("offset") {
                select.offset = Some(self.expr()?);
            } else {
                return Ok(());
            }
        }
    }

    /// Parses what follows `FROM`.
    fn tables(&mut self) -> Result<Vec<Joined>> {
        let mut tables = vec![self.table(false)?];
        loop {
            let has_condition = if self.accept(&Token::Comma) {
                tables.push(self.table(false)?);
                false
            } else if self.accept_word("cross") {
                self.expect_word("join")?;
                tables.push(self.table(false)?);
                false
            } else if self.accept_word("left") {
                self.accept_word("outer");
                self.expect_word("join")?;
                tables.push(self.table(true)?);
                true
            } else if self.accept_word("inner") {
                self.expect_word("join")?;
                tables.push(self.table(false)?);
                true
            } else if self.accept_word("join") {
                tables.push(self.table(false)?);
                true
            } else {
                return Ok(tables);
            };
            if !has_condition {
                continue;
            }
            let condition = if self.accept_word("on") {
                JoinCondition::On(self.expr()?)
            } else if self.accept_word("using") {
                JoinCondition::Using(self.parenthesized_list(|p| p.identifier("a column name"))?)
            } else {
                return Err(self.expected("ON or USING"));
            };
            let last = tables.len() - 1;
            tables[last].condition = condition;
        }
    }

    /// Parses a table in `FROM`, without a condition.
    fn table(&mut self, keep: bool) -> Result<Joined> {
        let mut named = None;
        let start = self.pos;
        let mut table = match self.is_subquery(0) {
            true => {
                self.is_in_from = true;
                From::Query(Box::new(self.subquery()?))
            }
            false => {
                let name = self.identifier("a table name")?;
                named = self.names.iter().rposition(|named| named.name == name);
                From::Table(name)
            }
        };
        if self.tables == MAX_TABLES {
            return Err(self.error(format!("a query can join up to {MAX_TABLES} tables")));
        }
        if !table.is_single() {
            self.tables += 1;
        }
        let has_as = self.accept_word("as");
        let is_name = self.is_name(&[CLAUSES, JOIN_WORDS]);
        let name = match &table {
            From::Table(table) if !has_as && !is_name => table.clone(),
            From::Query(_) if !has_as && !is_name => {
                return Err(self.expected("a name for the table"));
            }
            _ => self.identifier("a name for the table")?,
        };
        let mut columns = Vec::new();
        if (has_as || is_name) && *self.peek() == Token::LeftParen {
            columns = self.parenthesized_list(|p| p.identifier("a column name"))?;
        }
        if let Some(named) = named {
            let name = self.names[named].name.clone();
            self.mention(start, &name, !has_as && !is_name);
            (table, columns) = self.use_named(named, columns)?;
        } else if let From::Table(table_name) = &table
            && let Some(find) = &mut self.find
        {
            let found = find(table_name, &columns)?;
            let last = self.pos - 1;
            self.written.push(Written {
                name: table_name.clone(),
                alias: name.clone(),
                at: self.tokens[start].1..self.tokens[last].1 + self.token(last).len(),
            });
            if let From::Listed(_) = found {
                columns.clear();
            }
            table = found;
        }
        Ok(Joined {
            table,
            name,
            columns,
            is_named: named.is_some(),
            now: None,
            keep,
            condition: JoinCondition::None,
        })
    }

    fn mention(&mut self, token: usize, name: &str, is_read: bool) {
        let start = self.tokens[token].1;
        self.mentions.push(Mention {
            name: name.into(),
            at: start..start + self.token(token).len(),
            is_read,
        });
    }

    /// A query that `WITH` has given a name to, in place of a table.
    fn use_named(&mut self, place: usize, mut columns: Vec<String>) -> Result<(From, Vec<String>)> {
        let named = &self.names[place];
        if self.depth + QUERY_DEPTH + named.size.depth > MAX_DEPTH {
            return Err(self.error(TOO_DEEP));
        }
        if self.queries + named.size.queries > MAX_QUERIES {
            return Err(self.error(format!(
                "with the queries of WITH in their places, there are more than {MAX_QUERIES}"
            )));
        }
        if self.tables + named.tables > MAX_TABLES {
            return Err(self.error(format!("a query can join up to {MAX_TABLES} tables")));
        }
        self.queries += named.size.queries;
        self.tables += named.tables;
        // Names that are given here replace those that it has already.
        let others = named.columns.iter().skip(columns.len());
        columns.extend(others.cloned());
        Ok((From::Query(Box::new(named.query.clone())), columns))
    }

    /// Parses one of the things that a result is sorted or grouped by. A
    /// parameter would be the same for every row, so it can only be a mistake:
    /// it can't stand for a column.
    fn key(&mut self, clause: &str) -> Result<Expr> {
        let start = self.pos;
        let expr = self.expr()?;
        if let Expr::Parameter(_) = expr {
            self.pos = start;
            return Err(self.error(format!(
                "a parameter in {clause} can't stand for a column or its number"
            )));
        }
        Ok(expr)
    }

    fn item(&mut self) -> Result<Item> {
        if self.accept(&Token::Star) {
            return Ok(Item::All(None));
        }
        let next = |place: usize| self.tokens.get(self.pos + place).map(|(token, _)| token);
        if next(1) == Some(&Token::Dot) && next(2) == Some(&Token::Star) {
            let table = self.identifier("a table name")?;
            self.pos += 2;
            return Ok(Item::All(Some(table)));
        }
        let start = self.pos;
        let expr = self.expr()?;
        let end = self.pos;
        let has_as = self.accept_word("as");
        let is_name = self.is_name(&[CLAUSES]);
        let name = if has_as || is_name {
            self.identifier("a name for the column")?
        } else if let Expr::Column(name) = &expr {
            name.column.clone()
        } else {
            let last = end - 1;
            let end_at = self.tokens[last].1 + self.token(last).len();
            self.unnamed.push(self.tokens[start].1..end_at);
            self.text(start, end)
        };
        Ok(Item::Expr(expr, name))
    }

    /// A token as it is written in the statement.
    fn token(&self, pos: usize) -> &str {
        let (from, to) = (self.tokens[pos].1, self.tokens[pos + 1].1);
        // What follows a token can only be spaces and comments.
        let token = &self.sql[from..to];
        let length = match &self.tokens[pos].0 {
            Token::Text(text) => text.len() + text.matches('\'').count() + 2,
            Token::Blob(bytes) => 2 * bytes.len() + 3,
            Token::Word(word) => word.len(),
            Token::Name(name) => name.len() + name.matches('"').count() + 2,
            Token::Number(number) => number.len(),
            Token::Integer(_) => token.bytes().take_while(u8::is_ascii_digit).count(),
            Token::Parameter(_) => {
                let digits = token.bytes().skip(1).take_while(u8::is_ascii_digit);
                1 + digits.count()
            }
            other => other.to_string().len() - 2,
        };
        &token[..length]
    }

    /// What the statement says from one token up to another, with single spaces
    /// and without comments.
    fn text(&self, start: usize, end: usize) -> String {
        let mut text = String::new();
        for pos in start..end {
            let token = self.token(pos);
            text.push_str(token);
            let has_space = self.tokens[pos].1 + token.len() < self.tokens[pos + 1].1;
            if has_space && pos + 1 < end {
                text.push(' ');
            }
        }
        text
    }

    fn update(&mut self) -> Result<Statement> {
        let table = self.identifier("a table name")?;
        let changes = self.assignments()?;
        let filter = self.filter()?;
        Ok(Statement::Update {
            table,
            changes,
            now: None,
            filter,
            returning: self.returning()?,
        })
    }

    fn delete(&mut self) -> Result<Statement> {
        self.expect_word("from")?;
        let table = self.identifier("a table name")?;
        let filter = self.filter()?;
        Ok(Statement::Delete {
            table,
            filter,
            returning: self.returning()?,
        })
    }

    /// Parses a RETURNING clause, if there is one.
    fn returning(&mut self) -> Result<Vec<Item>> {
        match self.accept_word("returning") {
            true => self.list(Self::item),
            false => Ok(Vec::new()),
        }
    }

    /// Parses a WHERE clause, if there is one.
    fn filter(&mut self) -> Result<Option<Expr>> {
        if self.accept_word("where") {
            self.expr().map(Some)
        } else {
            Ok(None)
        }
    }

    // Expressions, from the loosest binding operator to the tightest: OR, AND,
    // NOT, IS NULL, comparison, IN and BETWEEN and LIKE, ||, + and -, * and / and
    // %, unary minus.

    fn expr(&mut self) -> Result<Expr> {
        let first = self.and_expr()?;
        self.chain(first, "or", Self::and_expr, Expr::Or)
    }

    fn and_expr(&mut self) -> Result<Expr> {
        let first = self.not_expr()?;
        self.chain(first, "and", Self::not_expr, Expr::And)
    }

    fn chain(
        &mut self,
        first: Expr,
        word: &str,
        term: fn(&mut Self) -> Result<Expr>,
        build: fn(Vec<Expr>) -> Expr,
    ) -> Result<Expr> {
        if !self.accept_word(word) {
            return Ok(first);
        }
        let mut terms = vec![first, term(self)?];
        while self.accept_word(word) {
            terms.push(term(self)?);
        }
        Ok(build(terms))
    }

    /// Runs `parse` one nesting level deeper.
    fn nested(&mut self, parse: fn(&mut Self) -> Result<Expr>) -> Result<Expr> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error(format!(
                "expression is nested more than {MAX_DEPTH} levels deep"
            )));
        }
        self.depth += 1;
        let expr = parse(self);
        self.depth -= 1;
        expr
    }

    fn not_expr(&mut self) -> Result<Expr> {
        if self.accept_word("not") {
            return Ok(Expr::Not(Box::new(self.nested(Self::not_expr)?)));
        }
        let operand = self.comparison()?;
        if !self.accept_word("is") {
            return Ok(operand);
        }
        let negated = self.accept_word("not");
        self.expect_word("null")?;
        Ok(Expr::IsNull {
            operand: Box::new(operand),
            negated,
        })
    }

    fn comparison(&mut self) -> Result<Expr> {
        let left = self.membership()?;
        let op = match self.peek() {
            Token::Eq => CompareOp::Eq,
            Token::NotEq => CompareOp::NotEq,
            Token::Less => CompareOp::Less,
            Token::LessEq => CompareOp::LessEq,
            Token::Greater => CompareOp::Greater,
            Token::GreaterEq => CompareOp::GreaterEq,
            _ => return Ok(left),
        };
        self.advance();
        let right = self.membership()?;
        Ok(Expr::Compare(op, Box::new(left), Box::new(right)))
    }

    fn membership(&mut self) -> Result<Expr> {
        let operand = self.concatenation()?;
        let is_operator = |token: &Token| matches!(token, Token::Word(w) if ["in", "between", "like"].contains(&&w[..]));
        // NOT can't follow an operand in any other way.
        let negated = matches!(self.peek(), Token::Word(w) if w == "not")
            && is_operator(&self.tokens[self.pos + 1].0);
        if negated {
            self.advance();
        }
        if self.accept_word("in") {
            if self.is_subquery(0) {
                let found = self.subquery_expr(Kind::In, Some(operand))?;
                return Ok(match negated {
                    true => Expr::Not(Box::new(found)),
                    false => found,
                });
            }
            let list = self.parenthesized_list(|p| p.nested(Self::expr))?;
            return Ok(Expr::In {
                operand: Box::new(operand),
                list,
                negated,
            });
        }
        if self.accept_word("between") {
            let low = Box::new(self.concatenation()?);
            self.expect_word("and")?;
            let high = Box::new(self.concatenation()?);
            return Ok(Expr::Between {
                operand: Box::new(operand),
                low,
                high,
                negated,
            });
        }
        if self.accept_word("like") {
            let pattern = Box::new(self.concatenation()?);
            let escape = match self.accept_word("escape") {
                true => Some(Box::new(self.concatenation()?)),
                false => None,
            };
            return Ok(Expr::Like {
                operand: Box::new(operand),
                pattern,
                escape,
                negated,
            });
        }
        Ok(operand)
    }

    fn concatenation(&mut self) -> Result<Expr> {
        self.calculation(Self::sum, |token| match token {
            Token::Concat => Some(Operator::Concat),
            _ => None,
        })
    }

    fn sum(&mut self) -> Result<Expr> {
        self.calculation(Self::product, |token| match token {
            Token::Plus => Some(Operator::Add),
            Token::Minus => Some(Operator::Subtract),
            _ => None,
        })
    }

    fn product(&mut self) -> Result<Expr> {
        self.calculation(Self::unary, |token| match token {
            Token::Star => Some(Operator::Multiply),
            Token::Slash => Some(Operator::Divide),
            Token::Percent => Some(Operator::Remainder),
            _ => None,
        })
    }

    fn calculation(
        &mut self,
        operand: fn(&mut Self) -> Result<Expr>,
        operator: fn(&Token) -> Option<Operator>,
    ) -> Result<Expr> {
        let first = operand(self)?;
        let mut rest = Vec::new();
        while let Some(operator) = operator(self.peek()) {
            self.advance();
            rest.push((operator, operand(self)?));
        }
        Ok(match rest.is_empty() {
            true => first,
            false => Expr::Calculate(Box::new(first), rest),
        })
    }

    fn unary(&mut self) -> Result<Expr> {
        if !self.accept(&Token::Minus) {
            return self.primary();
        }
        // A minus sign is folded into a literal here, because the smallest
        // integer has no positive counterpart.
        if let Token::Integer(magnitude) = *self.peek() {
            let Some(value) = 0i64.checked_sub_unsigned(magnitude) else {
                return Err(self.error(format!("integer -{magnitude} is out of range")));
            };
            self.advance();
            return Ok(Expr::Literal(Exact(Value::Integer(value))));
        }
        Ok(Expr::Negate(Box::new(self.nested(Self::unary)?)))
    }

    fn primary(&mut self) -> Result<Expr> {
        let value = match self.peek() {
            Token::Integer(i) => match i64::try_from(*i) {
                Ok(i) => Value::Integer(i),
                Err(_) => return Err(self.error(format!("integer {i} is out of range"))),
            },
            Token::Number(number) => self.number(number)?,
            Token::Text(s) => Value::Text(s.clone()),
            Token::Blob(bytes) => Value::Blob(bytes[..].into()),
            Token::Word(w) if w == "current_date" || w == "current_timestamp" => {
                let data_type = match &w[..] {
                    "current_date" => DataType::Date,
                    _ => DataType::Timestamp,
                };
                self.advance();
                self.uses_time = true;
                return Ok(Expr::Now(data_type));
            }
            Token::Word(w)
                if (w == "date" || w == "timestamp")
                    && matches!(self.tokens[self.pos + 1].0, Token::Text(_)) =>
            {
                let is_date = w == "date";
                self.advance();
                self.time(is_date)?
            }
            Token::Word(w) if w == "true" => Value::Boolean(true),
            Token::Word(w) if w == "false" => Value::Boolean(false),
            Token::Word(w) if w == "null" => Value::Null,
            Token::LeftParen if self.is_subquery(0) => {
                return self.subquery_expr(Kind::Value, None);
            }
            Token::Word(w) if w == "exists" && self.is_subquery(1) => {
                self.advance();
                return self.subquery_expr(Kind::Exists, None);
            }
            Token::LeftParen => {
                self.advance();
                let expr = self.nested(Self::expr)?;
                self.expect(&Token::RightParen)?;
                return Ok(expr);
            }
            Token::Word(w) if w == "case" => {
                self.advance();
                return self.case();
            }
            Token::Word(_) if self.tokens[self.pos + 1].0 == Token::LeftParen => {
                return self.call();
            }
            Token::Parameter(number) => {
                let number = *number;
                return self.parameter(number);
            }
            _ => return self.column_name().map(Expr::Column),
        };
        self.advance();
        Ok(Expr::Literal(Exact(value)))
    }

    /// The value of a number that isn't an integer.
    fn number(&self, number: &str) -> Result<Value> {
        if !number.contains(['e', 'E']) {
            return match Decimal::parse(number) {
                Some((decimal, true)) => Ok(Value::Decimal(decimal)),
                _ => Err(self.error(format!("number {number} has more than 38 digits"))),
            };
        }
        let value = number::parse_real(number);
        value.ok_or_else(|| self.error(format!("number {number} is out of range")))
    }

    /// The value of a text after `DATE` or `TIMESTAMP`.
    fn time(&self, is_date: bool) -> Result<Value> {
        let Token::Text(text) = self.peek() else {
            return Err(self.expected("a string"));
        };
        let value = match is_date {
            true => text.parse().map(Value::Date),
            false => text.parse().map(Value::Timestamp),
        };
        value.map_err(|_| {
            self.error(match is_date {
                true => "a DATE is written as '2027-01-31'",
                false => "a TIMESTAMP is written as '2027-01-31 23:59:59.5'",
            })
        })
    }

    fn column_name(&mut self) -> Result<Name> {
        let start = self.pos;
        let mut name = Name {
            table: None,
            column: self.identifier("an expression")?,
        };
        if self.accept(&Token::Dot) {
            let column = self.identifier("a column name")?;
            name.table = Some(std::mem::replace(&mut name.column, column));
        }
        let table = name.table.is_some().then_some(start);
        self.columns_at.push((table, self.pos - 1));
        Ok(name)
    }

    fn parameter(&mut self, number: Option<usize>) -> Result<Expr> {
        if self.is_script {
            return Err(self.error("a script can't have parameters"));
        }
        if *self.numbered.get_or_insert(number.is_some()) != number.is_some() {
            return Err(self.error("either all parameters have numbers or none"));
        }
        let number = number.unwrap_or(self.parameters + 1);
        if number > MAX_PARAMETERS {
            return Err(self.error(format!(
                "a statement can have up to {MAX_PARAMETERS} parameters"
            )));
        }
        self.parameters = self.parameters.max(number);
        self.advance();
        Ok(Expr::Parameter(number - 1))
    }

    fn call(&mut self) -> Result<Expr> {
        let position = self.pos;
        let name = self.identifier("an expression")?;
        if let Some(function) = Summary::find(&name) {
            return self.aggregate(function);
        }
        if name == "cast" {
            return self.cast();
        }
        if name == "extract" {
            return self.extract();
        }
        let Some(function) = Function::find(&name) else {
            self.pos = position;
            return Err(self.error(format!("there is no function '{name}'")));
        };
        let arguments = self.parenthesized_list(|p| p.nested(Self::expr))?;
        Ok(Expr::Call(function, arguments))
    }

    /// Parses what follows `EXTRACT`.
    fn extract(&mut self) -> Result<Expr> {
        self.expect(&Token::LeftParen)?;
        let Some((field, _)) = Field::ALL
            .into_iter()
            .find(|(_, name)| self.accept_word(&name.to_ascii_lowercase()))
        else {
            let names = Field::ALL.map(|(_, name)| name).join(", ");
            return Err(self.expected(&format!("one of {names}")));
        };
        self.expect_word("from")?;
        let operand = self.nested(Self::expr)?;
        self.expect(&Token::RightParen)?;
        Ok(Expr::Call(Function::Extract(field), vec![operand]))
    }

    /// Parses what follows `CAST`.
    fn cast(&mut self) -> Result<Expr> {
        self.expect(&Token::LeftParen)?;
        let operand = self.nested(Self::expr)?;
        self.expect_word("as")?;
        let data_type = self.data_type()?;
        self.expect(&Token::RightParen)?;
        Ok(Expr::Cast(Box::new(Cast {
            operand,
            data_type,
            is_explicit: true,
        })))
    }

    /// Parses what follows the name of an aggregate.
    fn aggregate(&mut self, function: Summary) -> Result<Expr> {
        self.expect(&Token::LeftParen)?;
        let all = function == Summary::Count && self.accept(&Token::Star);
        let distinct = !all && self.accept_word("distinct");
        let operand = match all {
            true => None,
            false => Some(self.nested(Self::expr)?),
        };
        self.expect(&Token::RightParen)?;
        Ok(Expr::Aggregate(Box::new(Aggregate {
            function,
            distinct,
            operand,
        })))
    }

    /// Parses what follows `CASE`.
    fn case(&mut self) -> Result<Expr> {
        let operand = match self.accept_word("when") {
            true => None,
            false => {
                let operand = self.nested(Self::expr)?;
                self.expect_word("when")?;
                Some(Box::new(operand))
            }
        };
        let mut branches = Vec::new();
        loop {
            let condition = self.nested(Self::expr)?;
            self.expect_word("then")?;
            branches.push((condition, self.nested(Self::expr)?));
            if !self.accept_word("when") {
                break;
            }
        }
        let otherwise = match self.accept_word("else") {
            true => Some(Box::new(self.nested(Self::expr)?)),
            false => None,
        };
        self.expect_word("end")?;
        Ok(Expr::Case {
            operand,
            branches,
            otherwise,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;

    fn parse(sql: &str) -> Result<Statement> {
        match super::parse_command(sql)? {
            Command::Statement(statement) => Ok(statement),
            other => panic!("{other:?}"),
        }
    }

    fn int(i: i64) -> Expr {
        Expr::Literal(Exact(Value::Integer(i)))
    }

    fn col(name: &str) -> Expr {
        match name.split_once('.') {
            Some((table, column)) => Expr::Column(Name {
                table: Some(table.into()),
                column: column.into(),
            }),
            None => Expr::Column(Name {
                table: None,
                column: name.into(),
            }),
        }
    }

    fn eq(a: Expr, b: Expr) -> Expr {
        Expr::Compare(CompareOp::Eq, Box::new(a), Box::new(b))
    }

    fn filter(condition: &str) -> Expr {
        match parse(&format!("SELECT * FROM t WHERE {condition}")).unwrap() {
            Statement::Select(select) => select.filter.unwrap(),
            other => panic!("{other:?}"),
        }
    }

    /// The message and position of the syntax error in `sql`.
    fn error(sql: &str) -> (String, usize, usize) {
        match parse(sql) {
            Err(Error::Syntax {
                message,
                line,
                column,
            }) => (message, line, column),
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn update_and_delete() {
        assert_eq!(
            parse("UPDATE t SET a = 1, set = a = 2 WHERE a = 3;").unwrap(),
            Statement::Update {
                now: None,
                table: "t".into(),
                changes: vec![("a".into(), int(1)), ("set".into(), eq(col("a"), int(2)))],
                filter: Some(eq(col("a"), int(3))),
                returning: Vec::new(),
            }
        );
        assert_eq!(
            parse("delete from t").unwrap(),
            Statement::Delete {
                table: "t".into(),
                filter: None,
                returning: Vec::new(),
            }
        );
        for (sql, expected) in [
            ("UPDATE t a = 1", "expected SET, found 'a'"),
            ("UPDATE t SET a 1", "expected '=', found '1'"),
            ("DELETE t", "expected FROM, found 't'"),
            (
                "DELETE FROM t a = 1",
                "expected the end of the statement, found 'a'",
            ),
        ] {
            assert_eq!(error(sql).0, expected);
        }
    }

    #[test]
    fn create_table() {
        let column = |name: &str, data_type, not_null| Column {
            default: None,
            identity: None,
            added: None,
            name: name.into(),
            data_type,
            not_null,
        };
        assert_eq!(
            parse("create TABLE T (Id integer NOT NULL, text TEXT, ok Boolean);").unwrap(),
            Statement::CreateTable {
                name: "t".into(),
                columns: vec![
                    column("id", DataType::Integer, true),
                    column("text", DataType::Text, false),
                    column("ok", DataType::Boolean, false),
                ],
                rules: Rules::default(),
                if_missing: false,
            }
        );
    }

    #[test]
    fn if_it_exists() {
        for (sql, expected) in [
            ("DROP TABLE t", false),
            ("DROP TABLE IF EXISTS t", true),
            ("DROP TABLE if", false),
            ("DROP TABLE IF EXISTS if", true),
        ] {
            let Statement::DropTable { name, if_exists } = parse(sql).unwrap() else {
                panic!("{sql}");
            };
            assert_eq!((if_exists, sql.ends_with(&name)), (expected, true), "{sql}");
        }
        for (sql, expected) in [
            ("CREATE TABLE IF NOT EXISTS t (a INTEGER)", true),
            ("CREATE TABLE if (a INTEGER)", false),
        ] {
            let Statement::CreateTable { if_missing, .. } = parse(sql).unwrap() else {
                panic!("{sql}");
            };
            assert_eq!(if_missing, expected);
        }
        for (sql, expected) in [
            ("CREATE UNIQUE INDEX IF NOT EXISTS i ON t (a)", true),
            ("CREATE INDEX if ON t (a)", false),
        ] {
            let Statement::CreateIndex { if_missing, .. } = parse(sql).unwrap() else {
                panic!("{sql}");
            };
            assert_eq!(if_missing, expected);
        }
        parse("DROP INDEX IF EXISTS i").unwrap();
        for (sql, expected) in [
            (
                "DROP TABLE IF NOT EXISTS t",
                "expected the end of the statement, found 'not'",
            ),
            (
                "CREATE TABLE IF NOT t (a INTEGER)",
                "expected EXISTS, found 't'",
            ),
        ] {
            assert_eq!(error(sql).0, expected);
        }
    }

    #[test]
    fn keys_of_a_table() {
        let keys = |definition: &str| {
            let sql = format!("CREATE TABLE t ({definition})");
            let Statement::CreateTable { columns, rules, .. } = parse(&sql).unwrap() else {
                unreachable!()
            };
            let names: Vec<_> = columns
                .iter()
                .map(|c| (c.name.clone(), c.not_null))
                .collect();
            let keys: Vec<_> = rules
                .keys
                .iter()
                .map(|k| (k.primary, k.columns.join(" ")))
                .collect();
            (names, keys)
        };
        let names = |names: &[(&str, bool)]| -> Vec<(String, bool)> {
            names
                .iter()
                .map(|&(name, not_null)| (name.into(), not_null))
                .collect()
        };
        for definition in ["a TEXT NOT NULL PRIMARY KEY", "a TEXT primary key not null"] {
            let expected = (names(&[("a", true)]), vec![(true, "a".into())]);
            assert_eq!(keys(definition), expected);
        }
        assert_eq!(
            keys("a TEXT UNIQUE, b TEXT, UNIQUE (b, a), PRIMARY KEY (b)"),
            (
                names(&[("a", false), ("b", false)]),
                vec![
                    (false, "a".into()),
                    (false, "b a".into()),
                    (true, "b".into())
                ]
            )
        );
        // These words can still be names.
        assert_eq!(
            keys("primary TEXT, key TEXT, unique TEXT UNIQUE"),
            (
                names(&[("primary", false), ("key", false), ("unique", false)]),
                vec![(false, "unique".into())]
            )
        );
        for (definition, expected) in [
            ("a TEXT PRIMARY", "expected KEY, found ')'"),
            ("a TEXT UNIQUE PRIMARY KEY", "expected ')', found 'primary'"),
            ("a TEXT, PRIMARY KEY a", "expected '(', found 'a'"),
            ("a TEXT, UNIQUE ()", "expected a column name, found ')'"),
            (
                "PRIMARY KEY (a)",
                "expected a type, such as INTEGER or TEXT, found 'key'",
            ),
        ] {
            assert_eq!(error(&format!("CREATE TABLE t ({definition})")).0, expected);
        }
    }

    #[test]
    fn create_and_drop_index() {
        for (sql, unique) in [
            ("CREATE INDEX i ON t (a, b)", false),
            ("create unique index I on T (A, B);", true),
        ] {
            let expected = Statement::CreateIndex {
                name: "i".into(),
                table: "t".into(),
                columns: vec!["a".into(), "b".into()],
                unique,
                if_missing: false,
            };
            assert_eq!(parse(sql).unwrap(), expected);
        }
        let expected = Statement::DropIndex {
            name: "i".into(),
            if_exists: false,
        };
        assert_eq!(parse("DROP INDEX i").unwrap(), expected);
        // These words can still be names.
        parse("CREATE INDEX index ON on (drop)").unwrap();
        for (sql, expected) in [
            ("CREATE i", "expected TABLE, INDEX or VIEW, found 'i'"),
            ("CREATE UNIQUE TABLE t", "expected INDEX, found 'table'"),
            ("CREATE INDEX i (a)", "expected ON, found '('"),
            ("DROP t", "expected TABLE, INDEX or VIEW, found 't'"),
        ] {
            assert_eq!(error(sql).0, expected);
        }
    }

    #[test]
    fn insert() {
        assert_eq!(
            parse("INSERT INTO t (a, b) VALUES (1, 'it''s'), (NULL, '') -- done").unwrap(),
            Statement::Insert(Insert {
                conflict: None,
                now: None,
                overriding: false,
                table: "t".into(),
                columns: Some(vec!["a".into(), "b".into()]),
                returning: Vec::new(),
                rows: NewRows::Values(vec![
                    vec![int(1), Expr::Literal(Exact(Value::Text("it's".into())))],
                    vec![
                        Expr::Literal(Exact(Value::Null)),
                        Expr::Literal(Exact(Value::Text(String::new())))
                    ],
                ]),
            })
        );
    }

    #[test]
    fn select() {
        assert_eq!(
            parse("SELECT a, b FROM t").unwrap(),
            Statement::Select(Box::new(Select {
                distinct: false,
                items: vec![
                    Item::Expr(col("a"), "a".into()),
                    Item::Expr(col("b"), "b".into()),
                ],
                tables: vec![Joined {
                    table: From::Table("t".into()),
                    name: "t".into(),
                    columns: Vec::new(),
                    is_named: false,
                    now: None,
                    keep: false,
                    condition: JoinCondition::None,
                }],
                filter: None,
                group: vec![],
                group_filter: None,
                order: vec![],
                limit: None,
                offset: None,
            }))
        );
        let order = |name: &str, descending| OrderBy {
            expr: col(name),
            descending,
        };
        assert_eq!(
            parse(
                "SELECT DISTINCT order FROM t ORDER BY order DESC, by ASC, desc OFFSET 1 LIMIT 2"
            )
            .unwrap(),
            Statement::Select(Box::new(Select {
                distinct: true,
                items: vec![Item::Expr(col("order"), "order".into())],
                tables: vec![Joined {
                    table: From::Table("t".into()),
                    name: "t".into(),
                    columns: Vec::new(),
                    is_named: false,
                    now: None,
                    keep: false,
                    condition: JoinCondition::None,
                }],
                filter: None,
                group: vec![],
                group_filter: None,
                order: vec![
                    order("order", true),
                    order("by", false),
                    order("desc", false)
                ],
                limit: Some(int(2)),
                offset: Some(int(1)),
            }))
        );
        assert_eq!(
            error("SELECT a FROM t LIMIT 1 LIMIT 2").0,
            "expected the end of the statement, found 'limit'"
        );
    }

    #[test]
    fn columns_of_the_result_have_names() {
        let names = |list: &str| -> Vec<String> {
            let sql = format!("SELECT {list} FROM t");
            let Statement::Select(select) = parse(&sql).unwrap() else {
                unreachable!()
            };
            let name = |item| match item {
                Item::All(_) => "*".to_string(),
                Item::Expr(_, name) => name,
            };
            select.items.into_iter().map(name).collect()
        };
        assert_eq!(
            names("*, A, a AS B, a c, 1 of, 1 As end"),
            ["*", "a", "b", "c", "of", "end"]
        );
        assert_eq!(
            names("a  +  B*2, Length( 'it''s' ), a||'x'"),
            ["a + B*2", "Length( 'it''s' )", "a||'x'"]
        );
        assert_eq!(names("a -- one\n <> -- two\n 007"), ["a <> 007"]);
        assert_eq!(
            error("SELECT a AS FROM t").0,
            "expected a name for the column, found 'from'"
        );
    }

    #[test]
    fn calculations() {
        use Operator::*;
        let calculate = |first, rest| Expr::Calculate(Box::new(first), rest);
        assert_eq!(
            filter("a + 2 * 3 - 4 || b = -5 % 6"),
            eq(
                calculate(
                    calculate(
                        col("a"),
                        vec![
                            (Add, calculate(int(2), vec![(Multiply, int(3))])),
                            (Subtract, int(4))
                        ]
                    ),
                    vec![(Concat, col("b"))]
                ),
                calculate(int(-5), vec![(Remainder, int(6))]),
            )
        );
        // It is a tree of this depth in most languages.
        let long = filter(&vec!["1"; 100_000].join("-"));
        assert!(matches!(long, Expr::Calculate(_, rest) if rest.len() == 99_999));
    }

    #[test]
    fn membership_and_case() {
        let boxed = |expr| Box::new(expr);
        assert_eq!(
            filter("NOT a NOT IN (1, b) AND a BETWEEN 1 AND 2 AND c"),
            Expr::And(vec![
                Expr::Not(boxed(Expr::In {
                    operand: boxed(col("a")),
                    list: vec![int(1), col("b")],
                    negated: true,
                })),
                Expr::Between {
                    operand: boxed(col("a")),
                    low: boxed(int(1)),
                    high: boxed(int(2)),
                    negated: false,
                },
                col("c"),
            ])
        );
        assert_eq!(
            filter("a LIKE b ESCAPE c = d"),
            eq(
                Expr::Like {
                    operand: boxed(col("a")),
                    pattern: boxed(col("b")),
                    escape: Some(boxed(col("c"))),
                    negated: false,
                },
                col("d")
            )
        );
        assert_eq!(
            filter("CASE a WHEN 1 THEN b WHEN 2 THEN c ELSE 3 END"),
            Expr::Case {
                operand: Some(boxed(col("a"))),
                branches: vec![(int(1), col("b")), (int(2), col("c"))],
                otherwise: Some(boxed(int(3))),
            }
        );
        assert_eq!(
            filter("abs(a) = length"),
            eq(Expr::Call(Function::Abs, vec![col("a")]), col("length"))
        );
        for (condition, expected) in [
            ("a IN ()", "expected an expression, found ')'"),
            (
                "a BETWEEN 1",
                "expected AND, found the end of the statement",
            ),
            ("CASE END", "expected WHEN, found the end of the statement"),
            (
                "CASE WHEN a THEN b",
                "expected END, found the end of the statement",
            ),
            ("a NOT b", "expected the end of the statement, found 'not'"),
            ("what(1)", "there is no function 'what'"),
        ] {
            assert_eq!(
                error(&format!("SELECT * FROM t WHERE {condition}")).0,
                expected
            );
        }
        let deep = format!("{}1{}", "abs(".repeat(1000), ")".repeat(1000));
        assert!(error(&format!("SELECT {deep}")).0.contains("nested"));
        let deep = format!(
            "{}1{}",
            "case when ".repeat(1000),
            " then 1 end".repeat(1000)
        );
        assert!(error(&format!("SELECT {deep}")).0.contains("nested"));
    }

    #[test]
    fn transactions() {
        let cases = [
            ("BEGIN", Command::Begin),
            ("begin transaction;", Command::Begin),
            ("COMMIT;", Command::Commit),
            ("Commit Transaction", Command::Commit),
            ("ROLLBACK", Command::Rollback),
            ("ROLLBACK TRANSACTION", Command::Rollback),
        ];
        for (sql, command) in cases {
            assert_eq!(super::parse_command(sql).unwrap(), command, "{sql}");
        }
        assert!(super::parse_command("BEGIN COMMIT").is_err());
        // These words can still be names.
        parse("CREATE TABLE begin (commit TEXT, transaction INTEGER)").unwrap();
    }

    #[test]
    fn precedence() {
        assert_eq!(
            filter("NOT a = 1 AND b OR c AND d IS NOT NULL"),
            Expr::Or(vec![
                Expr::And(vec![Expr::Not(Box::new(eq(col("a"), int(1)))), col("b")]),
                Expr::And(vec![
                    col("c"),
                    Expr::IsNull {
                        operand: Box::new(col("d")),
                        negated: true
                    }
                ]),
            ])
        );
        assert_eq!(
            filter("a AND (b OR c)"),
            Expr::And(vec![col("a"), Expr::Or(vec![col("b"), col("c")])])
        );
        assert_eq!(
            filter("a = b IS NULL"),
            Expr::IsNull {
                operand: Box::new(eq(col("a"), col("b"))),
                negated: false
            }
        );
        assert_eq!(
            filter("-a = -1"),
            eq(Expr::Negate(Box::new(col("a"))), int(-1))
        );
    }

    #[test]
    fn integer_range() {
        assert_eq!(filter("-9223372036854775808"), int(i64::MIN));
        assert_eq!(filter("9223372036854775807"), int(i64::MAX));
        for sql in [
            "SELECT * FROM t WHERE 9223372036854775808",
            "SELECT * FROM t WHERE -9223372036854775809",
            "SELECT * FROM t WHERE 99999999999999999999999",
        ] {
            assert!(error(sql).0.contains("out of range"), "{sql}");
        }
    }

    #[test]
    fn errors_have_positions() {
        assert_eq!(
            error("SELECT *\nFORM t"),
            ("expected FROM, found 'form'".into(), 2, 1)
        );
        assert_eq!(
            error("INSERT INTO t VALUES ('é', 'x"),
            ("string is not closed".into(), 1, 28)
        );
        assert_eq!(
            error("SELECT a $"),
            ("unexpected character '$'".into(), 1, 10)
        );
        assert_eq!(error("SELECT é"), ("unexpected character 'é'".into(), 1, 8));
        assert_eq!(
            error(""),
            (
                "expected a statement such as CREATE, INSERT, SELECT or BEGIN, \
                 found the end of the statement"
                    .into(),
                1,
                1
            )
        );
    }

    #[test]
    fn rejects_malformed_statements() {
        for sql in [
            "SELECT * FROM t; SELECT * FROM t",
            "SELECT * FROM select",
            "SELECT * FROM t WHERE a = b = c",
            "SELECT * FROM t WHERE 1a",
            "SELECT * FROM t WHERE (a",
            "CREATE TABLE t ()",
            "CREATE TABLE t (a)",
            "INSERT INTO t VALUES ()",
            "INSERT INTO t VALUES (1,)",
        ] {
            error(sql);
        }
    }

    #[test]
    fn deep_nesting_is_an_error_but_long_chains_are_fine() {
        let deep = format!("{}a{}", "(".repeat(100_000), ")".repeat(100_000));
        assert!(
            error(&format!("SELECT * FROM t WHERE {deep}"))
                .0
                .contains("nested")
        );
        let nots = "NOT ".repeat(100_000);
        assert!(
            error(&format!("SELECT * FROM t WHERE {nots} a"))
                .0
                .contains("nested")
        );

        match filter(&vec!["a"; 100_000].join(" OR ")) {
            Expr::Or(terms) => assert_eq!(terms.len(), 100_000),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parameters() {
        let count = |sql: &str| super::parse(sql).unwrap().1;
        assert_eq!(count("SELECT a FROM t WHERE b = '?' -- ?"), 0);
        assert_eq!(count("INSERT INTO t VALUES (?, ?), (?, 1)"), 3);
        assert_eq!(count("SELECT ?2 + ?1 + ?2"), 2);
        assert_eq!(count("SELECT ?7"), 7);
        assert_eq!(count("SELECT ?65535"), 65_535);
        assert_eq!(
            filter("a=? AND ?=b"),
            Expr::And(vec![
                eq(col("a"), Expr::Parameter(0)),
                eq(Expr::Parameter(1), col("b")),
            ])
        );
        assert_eq!(filter("a = ?02"), eq(col("a"), Expr::Parameter(1)));

        for (sql, message, column) in [
            (
                "SELECT ?, ?1",
                "either all parameters have numbers or none",
                11,
            ),
            (
                "SELECT ?1, ?",
                "either all parameters have numbers or none",
                12,
            ),
            (
                "SELECT ?0",
                "a parameter is '?', or '?1' to '?65535', but found '?0'",
                8,
            ),
            (
                "SELECT ?65536",
                "a parameter is '?', or '?1' to '?65535', but found '?65536'",
                8,
            ),
            (
                "SELECT ?name",
                "a parameter is '?', or '?1' to '?65535', but found '?name'",
                8,
            ),
            (
                "SELECT a FROM t ORDER BY a, (?) DESC",
                "a parameter in ORDER BY can't stand for a column or its number",
                29,
            ),
            (
                "SELECT 1 FROM t GROUP BY ?",
                "a parameter in GROUP BY can't stand for a column or its number",
                26,
            ),
            (
                "SELECT a FROM t WHERE a=?AND b",
                "a parameter is '?', or '?1' to '?65535', but found '?AND'",
                25,
            ),
            ("SELECT a FROM ?", "expected a table name, found '?'", 15),
            (
                "SELECT 1 ?2",
                "expected the end of the statement, found '?2'",
                10,
            ),
        ] {
            assert_eq!(error(sql), (message.into(), 1, column), "{sql}");
        }

        let many = |count: usize| format!("SELECT 1 IN ({}?)", "?, ".repeat(count - 1));
        assert_eq!(count(&many(65_535)), 65_535);
        assert!(error(&many(65_536)).0.contains("up to 65535 parameters"));
    }

    #[test]
    fn returning() {
        let items = vec![Item::All(None), Item::Expr(col("a"), "b".into())];
        for (sql, expected) in [
            ("INSERT INTO t VALUES (1) RETURNING *, a b", &items[..]),
            ("UPDATE t SET a = 1 WHERE a = 2 RETURNING *, a AS b", &items),
            ("UPDATE t SET a = b RETURNING *, a AS b;", &items),
            ("DELETE FROM t RETURNING *, a AS b", &items),
            ("DELETE FROM t WHERE returning RETURNING a", &items[..0]),
        ] {
            let (Statement::Insert(Insert { returning, .. })
            | Statement::Update { returning, .. }
            | Statement::Delete { returning, .. }) = parse(sql).unwrap()
            else {
                panic!("{sql}");
            };
            if expected.is_empty() {
                assert_eq!(returning, [Item::Expr(col("a"), "a".into())], "{sql}");
            } else {
                assert_eq!(returning, expected, "{sql}");
            }
        }
        assert!(parse("DELETE FROM t RETURNING").is_err());
        assert!(parse("SELECT a FROM t RETURNING a").is_err());
    }

    #[test]
    fn scripts() {
        let parts = |sql: &str| -> Vec<String> {
            let commands = parse_script(sql).unwrap().into_iter();
            commands.map(|(_, part)| sql[part].to_string()).collect()
        };
        assert!(parts("").is_empty());
        assert!(parts(" ; -- ;\n;").is_empty());
        assert_eq!(
            parts("-- a\nBEGIN; ;INSERT INTO t VALUES ('a;b') ;COMMIT"),
            ["BEGIN", "INSERT INTO t VALUES ('a;b') ", "COMMIT"]
        );
        let error = |sql: &str| parse_script(sql).unwrap_err().to_string();
        assert_eq!(
            error("BEGIN;\nCOMMIT COMMIT"),
            "syntax error at line 2, column 8: expected the end of the statement, found 'commit'"
        );
        assert_eq!(
            error("SELECT ?"),
            "syntax error at line 1, column 8: a script can't have parameters"
        );
    }

    #[test]
    fn tables_in_from() {
        let tables = |sql: &str| match parse(&format!("SELECT 1 FROM {sql}")) {
            Ok(Statement::Select(select)) => select.tables,
            other => panic!("{sql}: {other:?}"),
        };
        let table = |table: &str, name: &str, keep, condition| Joined {
            table: From::Table(table.into()),
            name: name.into(),
            columns: Vec::new(),
            is_named: false,
            now: None,
            keep,
            condition,
        };
        let on = || JoinCondition::On(eq(col("a.x"), col("y")));
        assert_eq!(
            tables("t a, u AS b CROSS JOIN v WHERE TRUE"),
            [
                table("t", "a", false, JoinCondition::None),
                table("u", "b", false, JoinCondition::None),
                table("v", "v", false, JoinCondition::None),
            ]
        );
        assert_eq!(
            tables("a JOIN b ON a.x = y INNER JOIN b c USING (x, y) LEFT JOIN d ON a.x = y"),
            [
                table("a", "a", false, JoinCondition::None),
                table("b", "b", false, on()),
                table(
                    "b",
                    "c",
                    false,
                    JoinCondition::Using(vec!["x".into(), "y".into()])
                ),
                table("d", "d", true, on()),
            ]
        );
        assert_eq!(
            tables("a LEFT OUTER JOIN b ON a.x = y"),
            tables("a LEFT JOIN b ON a.x = y")
        );
        for (sql, expected) in [
            (
                "a JOIN b",
                "expected ON or USING, found the end of the statement",
            ),
            ("a JOIN b WHERE TRUE", "expected ON or USING, found 'where'"),
            (
                "a CROSS JOIN b ON TRUE",
                "expected the end of the statement, found 'on'",
            ),
            (
                "a RIGHT JOIN b ON TRUE",
                "expected the end of the statement, found 'right'",
            ),
            (
                "a NATURAL JOIN b",
                "expected the end of the statement, found 'natural'",
            ),
            (
                "a,",
                "expected a table name, found the end of the statement",
            ),
            ("a LEFT b ON TRUE", "expected JOIN, found 'b'"),
        ] {
            assert_eq!(error(&format!("SELECT 1 FROM {sql}")).0, expected, "{sql}");
        }
        let many = |count: usize| format!("t{}", ", t".repeat(count - 1));
        assert_eq!(tables(&many(64)).len(), 64);
        let message = error(&format!("SELECT 1 FROM {}", many(65))).0;
        assert_eq!(message, "a query can join up to 64 tables");
        assert_eq!(
            error("SELECT a. FROM t").0,
            "expected a column name, found 'from'"
        );
        assert_eq!(
            error("SELECT a.b.c FROM t").0,
            "expected the end of the statement, found '.'"
        );
    }
}
