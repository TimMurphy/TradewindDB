//! A shell that runs SQL from a terminal or a pipe.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal, Write};
use std::process::ExitCode;

use tradewinddb::{Database, QueryResult, Value};

const USAGE: &str = "\
usage: tradewind [--] <database file>

Runs SQL statements, each ending with a semicolon, from standard input.
Creates the database file if it doesn't exist.
Put -- before a file name that starts with a dash.
";

fn main() -> ExitCode {
    let path = match parse_args(std::env::args_os().skip(1).collect()) {
        Args::Open(path) => path,
        Args::Help => {
            let _ = io::stdout().write_all(USAGE.as_bytes());
            return ExitCode::SUCCESS;
        }
        Args::Invalid => {
            let _ = io::stderr().write_all(USAGE.as_bytes());
            return ExitCode::from(2);
        }
    };
    let mut errors = io::stderr();
    let mut db = match Database::open(&path) {
        Ok(db) => db,
        Err(e) => {
            let _ = writeln!(errors, "can't open {}: {e}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let interactive = io::stdin().is_terminal();
    let output = io::BufWriter::new(Output {
        inner: io::stdout().lock(),
        closed: false,
    });
    let result = run(
        &mut db,
        io::stdin().lock(),
        output,
        &mut errors,
        interactive,
    );
    let mut success = match result {
        Ok(success) => success,
        Err(e) => {
            let _ = writeln!(errors, "I/O error: {e}");
            false
        }
    };
    if let Err(e) = db.close() {
        let _ = writeln!(
            errors,
            "the database was not closed properly: {e}\n\
             What was committed is safe, but keep the files {0}-log and {0}-log2, if they exist, \
             with the database until it has been opened and closed again.",
            path.display()
        );
        success = false;
    }
    if success {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[derive(Debug, PartialEq)]
enum Args {
    Open(OsString),
    Help,
    Invalid,
}

fn parse_args(args: Vec<OsString>) -> Args {
    match args.as_slice() {
        [flag, path] if flag == "--" => Args::Open(path.clone()),
        [flag] if flag == "--help" || flag == "-h" => Args::Help,
        [path] if !path.as_encoded_bytes().starts_with(b"-") => Args::Open(path.clone()),
        _ => Args::Invalid,
    }
}

/// Writes to `inner` until its reader goes away, as in `tradewind x | head`,
/// and then discards the rest. The statements still to come have to run
/// whether or not anyone reads their results.
struct Output<W> {
    inner: W,
    closed: bool,
}

impl<W: Write> Output<W> {
    fn attempt<T>(
        &mut self,
        if_closed: T,
        action: impl FnOnce(&mut W) -> io::Result<T>,
    ) -> io::Result<T> {
        if self.closed {
            return Ok(if_closed);
        }
        match action(&mut self.inner) {
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                self.closed = true;
                Ok(if_closed)
            }
            result => result,
        }
    }
}

impl<W: Write> Write for Output<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.attempt(bytes.len(), |inner| inner.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.attempt((), W::flush)
    }
}

/// Runs statements until the input ends. An error stops the run, unless the
/// shell is interactive. Returns whether the run got to the end.
fn run(
    db: &mut Database,
    mut input: impl BufRead,
    mut output: impl Write,
    errors: &mut impl Write,
    interactive: bool,
) -> io::Result<bool> {
    let mut splitter = Splitter::default();
    let mut line = Vec::new();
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

        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            if interactive {
                writeln!(output)?;
                output.flush()?;
            }
            // Running this could apply half of a script that was cut off, or
            // something that the user decided not to finish.
            let complete = is_blank(&splitter.text);
            if !complete {
                let _ = writeln!(
                    errors,
                    "the last statement was not run, because it doesn't end with a semicolon"
                );
            }
            let ended = !db.in_transaction();
            if !ended {
                let _ = writeln!(
                    errors,
                    "the transaction was rolled back, because it wasn't ended with COMMIT"
                );
            }
            return Ok((complete && ended) || interactive);
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            let _ = writeln!(errors, "a line was ignored, because it isn't valid UTF-8");
            if interactive {
                continue;
            }
            return Ok(false);
        };

        for sql in splitter.push(text) {
            if is_blank(&sql) {
                continue;
            }
            match db.execute(sql.trim_start()) {
                Ok(result) => {
                    print(&mut output, &result)?;
                    // Whoever sent the statement may be waiting for this.
                    output.flush()?;
                }
                Err(e) => {
                    let _ = writeln!(errors, "{e}");
                    if !interactive {
                        return Ok(false);
                    }
                }
            }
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
        QueryResult::Begun => writeln!(output, "Transaction started."),
        QueryResult::Committed => writeln!(output, "Transaction committed."),
        QueryResult::RolledBack => writeln!(output, "Transaction rolled back."),
        QueryResult::Created => writeln!(output, "Table created."),
        QueryResult::IndexCreated => writeln!(output, "Index created."),
        QueryResult::IndexDropped => writeln!(output, "Index dropped."),
        QueryResult::Inserted(count) => writeln!(output, "Inserted {}.", plural(*count)),
        QueryResult::Updated(count) => writeln!(output, "Updated {}.", plural(*count)),
        QueryResult::Deleted(count) => writeln!(output, "Deleted {}.", plural(*count)),
        QueryResult::Rows { columns, rows } => print_rows(output, columns, rows),
    }
}

fn print_rows(output: &mut impl Write, columns: &[String], rows: &[Vec<Value>]) -> io::Result<()> {
    // A column can be called by an expression with any characters in it.
    let columns: Vec<_> = columns.iter().map(|name| escape(name)).collect();
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| row.iter().map(|value| escape(&value.to_string())).collect())
        .collect();
    let widths: Vec<usize> = columns
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let widest = cells.iter().map(|row| row[i].chars().count()).max();
            name.chars().count().max(widest.unwrap_or(0))
        })
        .collect();

    print_row(output, &columns, &widths)?;
    let rule: Vec<_> = widths.iter().map(|&width| "-".repeat(width)).collect();
    writeln!(output, "{}", rule.join("-+-"))?;
    for row in &cells {
        print_row(output, row, &widths)?;
    }
    writeln!(output, "({})", plural(rows.len() as u64))
}

/// Escapes the characters that could break up the table, or that a terminal
/// would act on: control characters, line separators, and those that change
/// the direction of text.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        let unsafe_to_print = c.is_control()
            || matches!(c,
                '\u{61C}' | '\u{200E}' | '\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
        if unsafe_to_print {
            escaped.extend(c.escape_default());
        } else {
            escaped.push(c);
        }
    }
    escaped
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs an interactive session on a new database, and returns its output,
    /// its errors and the ids in table `t` afterwards.
    fn session(name: &str, input: &[u8]) -> (String, String, String) {
        let name = format!("tradewind-session-{}-{name}.tradewind", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER)").unwrap();

        let (mut output, mut errors) = (Vec::new(), Vec::new());
        assert!(run(&mut db, input, &mut output, &mut errors, true).unwrap());
        let rows = format!("{:?}", db.execute("SELECT id FROM t").unwrap());
        drop(db);
        std::fs::remove_file(&path).unwrap();
        let text = |bytes| String::from_utf8(bytes).unwrap();
        (text(output), text(errors), rows)
    }

    #[test]
    fn a_session_continues_after_errors() {
        let input = b"SELEC;\nINSERT INTO t VALUES\n\xE9\n(7);\n";
        let (output, errors, rows) = session("errors", input);
        assert!(errors.contains("syntax error"), "{errors}");
        assert!(errors.contains("UTF-8"), "{errors}");
        assert!(output.contains("Inserted 1 row."), "{output}");
        assert!(rows.contains("[Integer(7)]"), "{rows}");
    }

    #[test]
    fn ending_a_session_abandons_an_unfinished_statement() {
        let (_, errors, rows) = session("unfinished", b"INSERT INTO t VALUES (7)\n");
        assert!(errors.contains("was not run"), "{errors}");
        assert!(rows.ends_with("rows: [] }"), "{rows}");
    }

    #[test]
    fn ending_a_session_rolls_back_an_open_transaction() {
        let input = b"BEGIN;\nINSERT INTO t VALUES (7);\n";
        let (output, errors, _) = session("transaction", input);
        assert!(output.contains("Transaction started."), "{output}");
        assert!(errors.contains("was rolled back"), "{errors}");
    }

    #[test]
    fn arguments() {
        let parse = |args: &[&str]| parse_args(args.iter().map(OsString::from).collect());
        assert_eq!(parse(&["a.db"]), Args::Open("a.db".into()));
        assert_eq!(parse(&["--", "--help"]), Args::Open("--help".into()));
        assert_eq!(parse(&["--help"]), Args::Help);
        assert_eq!(parse(&["-h"]), Args::Help);
        for args in [&[][..], &["--version"], &["--"], &["a", "b"]] {
            assert_eq!(parse(args), Args::Invalid, "{args:?}");
        }
    }

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(escape("a\nb\x1b[31m\u{202E}"), "a\\nb\\u{1b}[31m\\u{202e}");
        assert_eq!(escape("h\u{e9}llo \\ 'x'"), "h\u{e9}llo \\ 'x'");
    }
}
