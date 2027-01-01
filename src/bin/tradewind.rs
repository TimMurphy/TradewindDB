//! A shell that runs SQL from a terminal or a pipe.

#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal, Write};
use std::process::ExitCode;

use tradewinddb::{Database, Options, Prepared, QueryResult, TableInfo, Value, ViewInfo};

const USAGE: &str = "\
usage: tradewind [--csv] [--read-only] [--] <database file>

Runs SQL statements, each ending with a semicolon, from standard input.
Creates the database file if it doesn't exist.
With --csv, rows are printed as CSV, and nothing else is.
With --read-only, the file has to exist, and nothing can be changed.
Put -- before a file name that starts with a dash.
With --version, only the version is printed.
";

const HELP: &str = "\
Statements end with a semicolon, and can take up several lines.
These are on a line of their own, without a semicolon:
  .tables          lists the tables and views
  .indexes         lists the indexes
  .schema [name]   shows how the tables with their indexes, and the views, can be created
  .mode csv        prints rows as CSV, and nothing else
  .mode table      prints rows as a table again
  .backup <file>   copies the database to a new file
  .compact         writes the database again without unused space
  .dump            prints the database as SQL statements that make the same one again
  .check           goes through the whole database to find damage
  .help            shows this
  .quit            leaves the shell
";

fn main() -> ExitCode {
    let (path, mode, options) = match parse_args(std::env::args_os().skip(1).collect()) {
        Args::Open(path, mode, options) => (path, mode, options),
        Args::Help => {
            let _ = io::stdout().write_all(USAGE.as_bytes());
            return ExitCode::SUCCESS;
        }
        Args::Version => {
            let _ = writeln!(io::stdout(), "tradewind {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Args::Invalid => {
            let _ = io::stderr().write_all(USAGE.as_bytes());
            return ExitCode::from(2);
        }
    };
    let mut errors = io::stderr();
    let mut db = match options.open(&path) {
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
        mode,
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
    Open(OsString, Mode, Options),
    Help,
    Version,
    Invalid,
}

/// How results are printed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Table,
    /// Only rows are, so that another program can read them.
    Csv,
}

fn parse_args(args: Vec<OsString>) -> Args {
    let (mut mode, mut options) = (Mode::Table, Options::new());
    let mut args = args.as_slice();
    while let [flag, rest @ ..] = args {
        if flag == "--csv" {
            mode = Mode::Csv;
        } else if flag == "--read-only" {
            options = options.read_only(true);
        } else {
            break;
        }
        args = rest;
    }
    match args {
        [flag, path] if flag == "--" => Args::Open(path.clone(), mode, options),
        [flag] if flag == "--help" || flag == "-h" => Args::Help,
        [flag] if flag == "--version" || flag == "-V" => Args::Version,
        [path] if !path.as_encoded_bytes().starts_with(b"-") => {
            Args::Open(path.clone(), mode, options)
        }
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
    mut mode: Mode,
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
            write_prompt(prompt, &mut output, errors, mode)?;
        }

        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            if interactive {
                write_prompt("\n", &mut output, errors, mode)?;
            }
            // Running this could apply half of a script that was cut off, or
            // something that the user decided not to finish.
            let complete = is_blank(&splitter.text);
            return Ok(end(db, complete, errors) || interactive);
        }
        let Ok(text) = std::str::from_utf8(&line) else {
            let _ = writeln!(errors, "a line was ignored, because it isn't valid UTF-8");
            if interactive {
                continue;
            }
            return Ok(false);
        };

        if is_blank(&splitter.text) && text.trim_start().starts_with('.') {
            let result = command(db, text, &mut output, &mut mode);
            output.flush()?;
            match result {
                Ok(Done::Yes) => {}
                Ok(Done::Quit) => return Ok(end(db, true, errors) || interactive),
                Err(Failure::Output(e)) => return Err(e),
                Err(Failure::Message(message)) => {
                    let _ = writeln!(errors, "{message}");
                    if !interactive {
                        return Ok(false);
                    }
                }
            }
            continue;
        }
        for sql in splitter.push(text) {
            if is_blank(&sql) {
                continue;
            }
            let result = execute(db, sql.trim_start(), &mut output, mode);
            // Whoever sent the statement may be waiting for this.
            output.flush()?;
            match result {
                Ok(()) => {}
                Err(Failure::Output(e)) => return Err(e),
                Err(Failure::Message(message)) => {
                    let _ = writeln!(errors, "{message}");
                    if !interactive {
                        return Ok(false);
                    }
                }
            }
        }
    }
}

/// Writes a prompt, which mustn't get among the rows if those are for another
/// program.
fn write_prompt(
    prompt: &str,
    output: &mut impl Write,
    errors: &mut impl Write,
    mode: Mode,
) -> io::Result<()> {
    match mode {
        Mode::Table => {
            output.write_all(prompt.as_bytes())?;
            output.flush()
        }
        Mode::Csv => {
            let _ = errors.write_all(prompt.as_bytes());
            Ok(())
        }
    }
}

/// Reports what is left over at the end of the input. Returns whether nothing is.
fn end(db: &Database, complete: bool, errors: &mut impl Write) -> bool {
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
    complete && ended
}

/// Why a statement or command didn't work.
enum Failure {
    /// It is wrong, or the database has a problem.
    Message(String),
    /// Its result couldn't be written.
    Output(io::Error),
}

impl From<tradewinddb::Error> for Failure {
    fn from(e: tradewinddb::Error) -> Failure {
        // It can have names and values from the database.
        Failure::Message(escape_lines(&e.to_string()))
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Failure {
        Failure::Output(e)
    }
}

/// Runs a statement and prints its result.
fn execute(
    db: &mut Database,
    sql: &str,
    output: &mut impl Write,
    mode: Mode,
) -> Result<(), Failure> {
    if mode == Mode::Table {
        let result = db.execute(sql)?;
        return Ok(print(output, &result)?);
    }
    // An error in it has to abort a transaction, so this leaves it to `execute`.
    let Some(prepared) = Prepared::new(sql).ok().filter(Prepared::has_rows) else {
        db.execute(sql)?;
        return Ok(());
    };
    // These don't all have to be in memory, unlike for a table, of which the
    // widths have to be known.
    let rows = db.query(&prepared, &[])?;
    print_csv(output, rows.columns().iter().map(|name| Some(&name[..])))?;
    for row in rows {
        let values = row?.into_values();
        let texts: Vec<_> = values
            .iter()
            .map(|value| match value {
                Value::Null => None,
                value => Some(value.to_string()),
            })
            .collect();
        print_csv(output, texts.iter().map(Option::as_deref))?;
    }
    Ok(())
}

/// Prints one line of CSV. Nothing between two commas is `NULL`, and two quotes
/// are an empty text.
fn print_csv<'t>(
    output: &mut impl Write,
    texts: impl Iterator<Item = Option<&'t str>>,
) -> io::Result<()> {
    let fields = texts.map(|text| match text {
        None => String::new(),
        Some(text) if text.is_empty() || text.contains([',', '"', '\n', '\r']) => {
            format!("\"{}\"", text.replace('"', "\"\""))
        }
        Some(text) => text.into(),
    });
    writeln!(output, "{}", fields.collect::<Vec<_>>().join(","))
}

enum Done {
    Yes,
    Quit,
}

/// Runs a command of the shell, which starts with a dot.
fn command(
    db: &mut Database,
    line: &str,
    output: &mut impl Write,
    mode: &mut Mode,
) -> Result<Done, Failure> {
    let words: Vec<_> = line.split_whitespace().collect();
    match words[..] {
        [".help"] => output.write_all(HELP.as_bytes())?,
        [".quit"] => return Ok(Done::Quit),
        [".mode", "csv"] => *mode = Mode::Csv,
        [".mode", "table"] => *mode = Mode::Table,
        [".tables"] => {
            let (tables, views) = definitions(db)?;
            let tables = tables.into_iter().map(|table| table.name);
            let mut names: Vec<_> = tables.collect();
            names.extend(views.into_iter().map(|view| view.name));
            names.sort_unstable();
            for name in names {
                writeln!(output, "{}", escape(&name))?;
            }
        }
        [".indexes"] => {
            for index in db.tables()?.iter().flat_map(|table| &table.indexes) {
                writeln!(output, "{}", escape(&index.name))?;
            }
        }
        [".backup", _, ..] => {
            db.back_up(argument(line, ".backup"))?;
            writeln!(output, "Database copied.")?;
        }
        [".dump"] => {
            // Another program gets it as it is.
            let problems = match io::stdout().is_terminal() {
                true => db.dump(Escaped(&mut *output))?,
                false => db.dump(&mut *output)?,
            };
            if !problems.is_empty() {
                let message = "the database is damaged, and the end of the dump says where";
                return Err(Failure::Message(message.into()));
            }
        }
        [".compact"] => {
            db.compact()?;
            writeln!(output, "Database compacted.")?;
        }
        [".check"] => {
            let problems = db.check()?;
            for problem in &problems {
                writeln!(output, "{}", escape(&problem.message))?;
            }
            if problems.iter().any(|problem| !problem.is_harmless) {
                return Err(Failure::Message("the database is damaged".into()));
            }
            writeln!(output, "No damage found.")?;
        }
        [".schema"] => {
            let (tables, views) = definitions(db)?;
            print_schema(output, &tables, &views)?;
        }
        [".schema", ..] => {
            let name = argument(line, ".schema");
            let (mut tables, mut views) = definitions(db)?;
            tables.retain(|table| table.name.eq_ignore_ascii_case(&name));
            views.retain(|view| view.name.eq_ignore_ascii_case(&name));
            if tables.is_empty() && views.is_empty() {
                let name = escape(&name);
                return Err(Failure::Message(format!(
                    "there is no table or view '{name}'"
                )));
            }
            print_schema(output, &tables, &views)?;
        }
        _ => {
            return Err(Failure::Message(format!(
                "'{}' is not a command; .help lists them",
                escape(line.trim())
            )));
        }
    }
    Ok(Done::Yes)
}

/// What follows a command: one name, which can have spaces, and be in quotes as in a
/// statement.
fn argument(line: &str, command: &str) -> String {
    let name = line.trim()[command.len()..].trim();
    let inner = name.strip_prefix('"').and_then(|n| n.strip_suffix('"'));
    inner.map_or(name.to_string(), |inner| inner.replace("\"\"", "\""))
}

/// The tables and views as they are at one time.
fn definitions(db: &mut Database) -> tradewinddb::Result<(Vec<TableInfo>, Vec<ViewInfo>)> {
    match db.in_transaction() {
        true => Ok((db.tables()?, db.views()?)),
        false => db.transaction(|db| Ok((db.tables()?, db.views()?))),
    }
}

fn print_schema(
    output: &mut impl Write,
    tables: &[TableInfo],
    views: &[ViewInfo],
) -> io::Result<()> {
    // Another program gets it as it is, so that it creates the same again.
    let for_terminal = io::stdout().is_terminal();
    let tables = tables.iter().flat_map(|table| {
        let indexes = table.indexes.iter().map(|index| &index.sql);
        std::iter::once(&table.sql).chain(indexes)
    });
    for sql in tables.chain(views.iter().map(|view| &view.sql)) {
        match for_terminal {
            true => writeln!(output, "{};", escape_lines(sql))?,
            false => writeln!(output, "{sql};")?,
        }
    }
    Ok(())
}

/// Divides input into statements at semicolons, ignoring those in strings,
/// names and comments.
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
    /// In double quotes, which work in the same way.
    Name,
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
                (State::Code, '"') => self.state = State::Name,
                (State::Code, '-') if after_dash => self.state = State::Comment,
                (State::Text, '\'') | (State::Name, '"') | (State::Comment, '\n') => {
                    self.state = State::Code;
                }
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
        QueryResult::TableCreated => writeln!(output, "Table created."),
        QueryResult::TableAltered => writeln!(output, "Table altered."),
        QueryResult::IndexAltered => writeln!(output, "Index altered."),
        QueryResult::TableDropped => writeln!(output, "Table dropped."),
        QueryResult::IndexCreated => writeln!(output, "Index created."),
        QueryResult::IndexDropped => writeln!(output, "Index dropped."),
        QueryResult::Reindexed => writeln!(output, "Index built again."),
        QueryResult::ViewCreated => writeln!(output, "View created."),
        QueryResult::ViewDropped => writeln!(output, "View dropped."),
        QueryResult::Inserted(count) => writeln!(output, "Inserted {}.", plural(*count)),
        QueryResult::Updated(count) => writeln!(output, "Updated {}.", plural(*count)),
        QueryResult::Deleted(count) => writeln!(output, "Deleted {}.", plural(*count)),
        QueryResult::Rows { columns, rows } => print_rows(output, columns, rows),
        _ => writeln!(output, "Done."),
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

/// Does that with everything that is written to it, except for line breaks.
struct Escaped<W>(W);

impl<W: Write> Write for Escaped<W> {
    /// To be called with whole characters.
    fn write(&mut self, text: &[u8]) -> io::Result<usize> {
        let escaped = escape_lines(&String::from_utf8_lossy(text));
        self.0.write_all(escaped.as_bytes())?;
        Ok(text.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Does that in each line of a longer text.
fn escape_lines(text: &str) -> String {
    let lines: Vec<_> = text.split('\n').map(escape).collect();
    lines.join("\n")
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
        assert!(run(&mut db, input, &mut output, &mut errors, true, Mode::Table).unwrap());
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
        let open = |path: &str, mode| Args::Open(path.into(), mode, Options::new());
        assert_eq!(parse(&["a.db"]), open("a.db", Mode::Table));
        assert_eq!(parse(&["--csv", "a.db"]), open("a.db", Mode::Csv));
        assert_eq!(parse(&["--csv", "--", "--csv"]), open("--csv", Mode::Csv));
        assert_eq!(parse(&["--", "--help"]), open("--help", Mode::Table));
        let read_only = Options::new().read_only(true);
        for args in [["--csv", "--read-only", "a"], ["--read-only", "--csv", "a"]] {
            let expected = Args::Open("a".into(), Mode::Csv, read_only.clone());
            assert_eq!(parse(&args), expected);
        }
        assert_eq!(parse(&["--help"]), Args::Help);
        assert_eq!(parse(&["-h"]), Args::Help);
        assert_eq!(parse(&["--version"]), Args::Version);
        assert_eq!(parse(&["-V"]), Args::Version);
        for args in [&[][..], &["--versions"], &["--"], &["a", "b"]] {
            assert_eq!(parse(args), Args::Invalid, "{args:?}");
        }
    }

    #[test]
    fn control_characters_are_escaped() {
        assert_eq!(escape("a\nb\x1b[31m\u{202E}"), "a\\nb\\u{1b}[31m\\u{202e}");
        assert_eq!(escape("h\u{e9}llo \\ 'x'"), "h\u{e9}llo \\ 'x'");
    }

    #[test]
    fn prompts_are_not_among_csv() {
        let input = b".mode csv\nINSERT INTO t VALUES (7);\nSELECT id\nFROM t;\n";
        let (output, errors, _) = session("csv", input);
        assert_eq!(output, "tradewind> id\n7\n");
        assert!(errors.ends_with("      ...> tradewind> \n"), "{errors}");
    }
}
