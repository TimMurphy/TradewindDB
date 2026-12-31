//! A shell that runs SQL from a terminal or a pipe.

#![forbid(unsafe_code)]

use std::io::{self, BufRead, IsTerminal, Write};
use std::process::ExitCode;

use tradewinddb::{Database, QueryResult, Value};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        eprintln!("usage: tradewind <database file>");
        return ExitCode::from(2);
    };
    let mut db = match Database::open(&path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("can't open {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    match run(&mut db) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        // The reader of our output has gone away, as in `tradewind x | head`.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("I/O error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Runs statements until the input ends. An error stops the run, unless the
/// input is a terminal. Returns whether the run got to the end.
fn run(db: &mut Database) -> io::Result<bool> {
    let interactive = io::stdin().is_terminal();
    let mut input = io::stdin().lock();
    let mut output = io::BufWriter::new(io::stdout().lock());
    let mut splitter = Splitter::default();
    loop {
        if interactive {
            let prompt = if is_blank(&splitter.text) {
                "tradewind> "
            } else {
                "      ...> "
            };
            output.write_all(prompt.as_bytes())?;
            output.flush()?;
        }
        let mut line = String::new();
        let at_end = input.read_line(&mut line)? == 0;
        let mut statements = splitter.push(&line);
        if at_end {
            // The last statement doesn't need a semicolon.
            statements.push(std::mem::take(&mut splitter.text));
        }
        for sql in statements {
            if is_blank(&sql) {
                continue;
            }
            match db.execute(sql.trim_start()) {
                Ok(result) => print(&mut output, &result)?,
                Err(e) => {
                    output.flush()?;
                    eprintln!("{e}");
                    if !interactive {
                        return Ok(false);
                    }
                }
            }
        }
        if at_end {
            if interactive {
                writeln!(output)?;
            }
            output.flush()?;
            return Ok(true);
        }
    }
}

/// Divides input into statements at semicolons, ignoring those in strings
/// and comments.
#[derive(Default)]
struct Splitter {
    /// The statement so far.
    text: String,
    state: State,
}

#[derive(Default)]
enum State {
    #[default]
    Code,
    /// Two quotes in a row leave a string and enter it again, which is as
    /// good as staying in it.
    Text,
    Comment,
}

impl Splitter {
    /// Adds input, and returns the statements that it completes.
    fn push(&mut self, input: &str) -> Vec<String> {
        let mut statements = Vec::new();
        for c in input.chars() {
            let after_dash = self.text.ends_with('-');
            self.text.push(c);
            match (&self.state, c) {
                (State::Code, ';') => statements.push(std::mem::take(&mut self.text)),
                (State::Code, '\'') => self.state = State::Text,
                (State::Code, '-') if after_dash => self.state = State::Comment,
                (State::Text, '\'') | (State::Comment, '\n') => self.state = State::Code,
                _ => {}
            }
        }
        statements
    }
}

/// Whether a statement has nothing in it but spaces and comments.
fn is_blank(sql: &str) -> bool {
    sql.lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line == ";" || line.starts_with("--")
    })
}

fn print(output: &mut impl Write, result: &QueryResult) -> io::Result<()> {
    match result {
        QueryResult::Created => writeln!(output, "Table created."),
        QueryResult::Inserted(count) => writeln!(output, "Inserted {}.", plural(*count)),
        QueryResult::Rows { columns, rows } => print_rows(output, columns, rows),
    }
}

fn print_rows(output: &mut impl Write, columns: &[String], rows: &[Vec<Value>]) -> io::Result<()> {
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(Value::to_string).collect())
        .collect();
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let widest = cells.iter().map(|row| row[i].chars().count()).max();
            name.chars().count().max(widest.unwrap_or(0))
        })
        .collect();

    print_row(output, columns, &widths)?;
    let rule: Vec<_> = widths.iter().map(|&width| "-".repeat(width)).collect();
    writeln!(output, "{}", rule.join("-+-"))?;
    for row in &cells {
        print_row(output, row, &widths)?;
    }
    writeln!(output, "({})", plural(rows.len() as u64))
}

fn print_row(output: &mut impl Write, cells: &[String], widths: &[usize]) -> io::Result<()> {
    let padded: Vec<_> = cells
        .iter()
        .zip(widths)
        .map(|(cell, &width)| format!("{cell:width$}"))
        .collect();
    writeln!(output, "{}", padded.join(" | ").trim_end())
}

fn plural(count: u64) -> String {
    let noun = if count == 1 { "row" } else { "rows" };
    format!("{count} {noun}")
}
