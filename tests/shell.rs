//! Tests of the `tradewind` shell, with its input piped in.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// A path for a test's database, deleted when dropped.
struct TempFile(PathBuf);

impl TempFile {
    fn new(name: &str) -> Self {
        let name = format!("tradewind-shell-{}-{name}.tradewind", std::process::id());
        let path = std::env::temp_dir().join(name);
        let _ = std::fs::remove_file(&path);
        TempFile(path)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// An INSERT into `t (id INTEGER, name TEXT)` of rows numbered from 0.
fn insert(rows: usize) -> String {
    let values: Vec<_> = (0..rows).map(|i| format!("({i}, 'some text')")).collect();
    format!("INSERT INTO t VALUES {};\n", values.join(", "))
}

const CREATE: &str = "CREATE TABLE t (id INTEGER, name TEXT);\n";

/// Runs the shell. Returns its output, its errors and whether it succeeded.
fn shell(path: &Path, input: &str) -> (String, String, bool) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_tradewind"))
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
        output.status.success(),
    )
}

#[test]
fn runs_piped_statements() {
    let file = TempFile::new("script");
    let path = &file.0;

    let script = "\
-- Semicolons in comments; and strings don't end a statement.
CREATE TABLE t (id INTEGER, -- the id; it's a number
                name TEXT);
INSERT INTO t VALUES (1, 'a;b'), (2, 'it''s; -- fine'); ;
SELECT * FROM t WHERE id = 1; SELECT name FROM t;
-- the end
";
    let expected = "\
Table created.
Inserted 2 rows.
id | name
---+-----
1  | a;b
(1 row)
name
-------------
a;b
it's; -- fine
(2 rows)
";
    assert_eq!(shell(path, script), (expected.into(), String::new(), true));

    // A new process finds the data, and stops at the first error.
    let script = "SELECT id FROM t WHERE id > 1;\nSELECT\n  * FORM t;\nSELECT id FROM t;";
    let expected = "id\n--\n2\n(1 row)\n";
    let error = "syntax error at line 2, column 5: expected FROM, found 'form'\n";
    assert_eq!(shell(path, script), (expected.into(), error.into(), false));
}

#[test]
fn a_name_can_have_a_semicolon() {
    let file = TempFile::new("quoted");
    let script = "CREATE TABLE \"a;'--\" (b INTEGER); INSERT INTO \"a;'--\" VALUES (1);\n.schema\n";
    let (output, errors, ok) = shell(&file.0, script);
    assert!(ok, "{errors}");
    assert!(output.contains("Inserted 1 row."), "{output}");
    let schema = "CREATE TABLE \"a;'--\" (\n  b INTEGER\n);";
    assert!(output.contains(schema), "{output}");

    // It can also have spaces, and what a terminal would act on.
    let script = "CREATE TABLE \"a \"\"\u{1b}[31m\" (b INTEGER UNIQUE);\n.tables\n\
                  .schema \"a \"\"\u{1b}[31m\"\n.schema a \"\u{1b}[31m\n";
    let (output, errors, ok) = shell(&file.0, script);
    assert!(ok, "{errors}");
    assert!(output.contains("a \"\\u{1b}[31m\na;'--\n"), "{output}");
    assert_eq!(output.matches("  b INTEGER UNIQUE").count(), 2, "{output}");
    let script = "INSERT INTO \"a \"\"\u{1b}[31m\" VALUES (1), (1);\n";
    let (_, errors, _) = shell(&file.0, script);
    assert!(errors.contains("\\u{1b}[31m'"), "{errors}");
}

#[test]
fn indexes_are_reported() {
    let file = TempFile::new("indexes");
    let script = "CREATE TABLE t (a INTEGER);\nCREATE INDEX i ON t (a);\nDROP INDEX i;\n";
    let (output, errors, success) = shell(&file.0, script);
    assert_eq!(output, "Table created.\nIndex created.\nIndex dropped.\n");
    assert!(success && errors.is_empty(), "{errors}");
}

#[test]
fn names_of_columns_are_escaped() {
    let file = TempFile::new("names");
    let (output, _, success) = shell(&file.0, "SELECT 'a\n\u{1b}[31m', 1;");
    let expected = "'a\\n\\u{1b}[31m' | 1\n----------------+--\na\\n\\u{1b}[31m   | 1\n(1 row)\n";
    assert!(success);
    assert_eq!(output, expected);
}

#[test]
fn updates_and_deletes_report_a_count() {
    let file = TempFile::new("counts");
    let script = format!(
        "{CREATE}{}UPDATE t SET name = 'a' WHERE id < 2; DELETE FROM t WHERE id = 2;",
        insert(4)
    );
    let expected = "Table created.\nInserted 4 rows.\nUpdated 2 rows.\nDeleted 1 row.\n";
    assert_eq!(
        shell(&file.0, &script),
        (expected.into(), String::new(), true)
    );
}

#[test]
fn a_script_that_is_cut_off_is_an_error() {
    let file = TempFile::new("cut-off");
    let script = format!("{CREATE}INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    let (output, errors, success) = shell(&file.0, &script);
    assert_eq!(output, "Table created.\n");
    assert!(errors.contains("was not run"), "{errors}");
    assert!(!success);
    assert!(shell(&file.0, "SELECT * FROM t;").0.ends_with("(0 rows)\n"));
}

#[test]
fn results_arrive_while_the_input_is_open() {
    let file = TempFile::new("replies");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tradewind"))
        .arg(&file.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(CREATE.as_bytes()).unwrap();
    let mut reply = String::new();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    stdout.read_line(&mut reply).unwrap();
    assert_eq!(reply, "Table created.\n");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn statements_run_after_the_reader_has_gone() {
    let file = TempFile::new("closed");
    let mut child = Command::new(env!("CARGO_BIN_EXE_tradewind"))
        .arg(&file.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(CREATE.as_bytes()).unwrap();
    let mut stdout = child.stdout.take().unwrap();
    stdout.read_exact(&mut [0]).unwrap();
    drop(stdout);
    let rest = format!(
        "{}SELECT * FROM t;\nINSERT INTO t VALUES (-7, '');",
        insert(2000)
    );
    stdin.write_all(rest.as_bytes()).unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    let (output, ..) = shell(&file.0, "SELECT id FROM t WHERE id = -7;");
    assert!(output.ends_with("(1 row)\n"), "{output}");
}

/// Runs the shell with a limit on the size of files, which stands in for a
/// full disk. The real limit is `limit` or twice that, depending on the
/// system. Returns its output and its errors.
#[cfg(unix)]
fn limited_shell(path: &Path, limit: u64, script: &str) -> (String, String) {
    let mut child = Command::new("sh")
        // Ignoring the signal turns it into an error from the write. The
        // limit is in units of 512 bytes in some shells, and 1,024 in others.
        .args(["-c", "trap '' XFSZ; ulimit -f \"$2\"; exec \"$0\" \"$1\""])
        .arg(env!("CARGO_BIN_EXE_tradewind"))
        .arg(path)
        .arg((limit / 512).to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(script.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    (
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

#[test]
fn databases_are_copied_and_compacted() {
    let (file, copy) = (TempFile::new("backup"), TempFile::new("its copy"));
    let path = copy.0.display();
    let script = format!("{CREATE}{}.backup \"{path}\"\n.compact\n", insert(100));
    let (output, errors, success) = shell(&file.0, &script);
    assert!(
        output.ends_with("Database copied.\nDatabase compacted.\n"),
        "{output}"
    );
    assert!(success, "{errors}");
    let (output, ..) = shell(&copy.0, "SELECT * FROM t;");
    assert!(output.ends_with("(100 rows)\n"), "{output}");
    let (_, errors, success) = shell(&file.0, &format!(".backup {path}\n"));
    assert!(errors.starts_with("I/O error") && !success, "{errors}");
}

#[test]
fn a_dump_is_a_script() {
    let (file, copy) = (TempFile::new("dump"), TempFile::new("from a dump"));
    let (output, errors, success) = shell(
        &file.0,
        "CREATE TABLE t (id INTEGER GENERATED ALWAYS AS IDENTITY, text TEXT);
         INSERT INTO t (text) VALUES ('a;
.quit
''b\u{1b}');",
    );
    assert!(success, "{output}{errors}");
    let (sql, errors, success) = shell(&file.0, ".dump\n");
    assert!(success, "{errors}");
    assert!(sql.contains("\n.quit\n''b\u{1b}');"), "{sql}");
    let (_, errors, success) = shell(&copy.0, &sql);
    assert!(success, "{errors}");
    assert_eq!(shell(&copy.0, ".dump\n").0, sql);
    let (_, errors, success) = shell(&file.0, "BEGIN;\n.dump\n");
    assert!(errors.contains("transaction") && !success, "{errors}");
}

#[test]
fn damage_is_shown() {
    let file = TempFile::new("check");
    let script = format!("{CREATE}{}.check\n", insert(100));
    let (output, errors, success) = shell(&file.0, &script);
    assert!(output.ends_with("No damage found.\n"), "{output}");
    assert!(success, "{errors}");

    let mut content = std::fs::read(&file.0).unwrap();
    let at = content.len() - 1000;
    content[at] ^= 1;
    std::fs::write(&file.0, &content).unwrap();
    let (output, errors, success) = shell(&file.0, ".check\n");
    assert!(output.contains(" is damaged\n"), "{output}");
    assert_eq!(errors, "the database is damaged\n");
    assert!(!success);
}

#[cfg(unix)]
#[test]
fn running_out_of_space_keeps_the_existing_data() {
    let file = TempFile::new("full");
    let (.., success) = shell(&file.0, &format!("{CREATE}{}", insert(100)));
    assert!(success);
    let before = std::fs::read(&file.0).unwrap();
    let (_, errors) = limited_shell(&file.0, 32 * 1024, &insert(2000));
    assert!(errors.starts_with("I/O error"), "{errors}");
    assert!(std::fs::read(&file.0).unwrap() == before);
    let (output, errors, _) = shell(&file.0, "SELECT * FROM t;");
    assert!(output.ends_with("(100 rows)\n"), "{output}{errors}");
}

/// There is space for the commit in the log, but not in the main file.
#[cfg(unix)]
#[test]
fn a_failure_to_close_is_reported() {
    let file = TempFile::new("close");
    assert!(shell(&file.0, &format!("{CREATE}{}", insert(3000))).2);
    let length = std::fs::metadata(&file.0).unwrap().len();
    // Even twice this limit doesn't let the main file grow.
    let (output, errors) = limited_shell(&file.0, length / 2, &insert(300));
    assert_eq!(output, "Inserted 300 rows.\n");
    assert!(errors.contains("not closed properly"), "{errors}");
    // With more space, nothing is missing.
    let (output, errors, success) = shell(&file.0, "SELECT * FROM t;");
    assert!(output.ends_with("(3300 rows)\n"), "{errors}");
    assert!(success);
}

#[test]
fn transactions_in_a_script() {
    let file = TempFile::new("transaction");
    let script = format!("{CREATE}BEGIN; INSERT INTO t VALUES (1, 'a'); COMMIT;");
    let (output, errors, success) = shell(&file.0, &script);
    assert_eq!(
        output,
        "Table created.\nTransaction started.\nInserted 1 row.\nTransaction committed.\n"
    );
    assert_eq!((errors.as_str(), success), ("", true));

    // Neither of these gets to its COMMIT.
    for (script, message) in [
        ("BEGIN; INSERT INTO t VALUES (2, 'b');", "was rolled back"),
        (
            "BEGIN; INSERT INTO t VALUES (3, 'c'); SELEC; COMMIT;",
            "syntax error",
        ),
    ] {
        let (_, errors, success) = shell(&file.0, script);
        assert!(errors.contains(message), "{errors}");
        assert!(!success);
        let (output, ..) = shell(&file.0, "SELECT * FROM t;");
        assert!(output.ends_with("(1 row)\n"), "{output}");
    }
}

/// Kills the shell while it is busy, and checks that every insert it had
/// confirmed is there.
#[test]
fn a_killed_shell_loses_nothing() {
    let file = TempFile::new("killed");
    assert!(shell(&file.0, CREATE).2);
    let mut confirmed = 0;
    for replies in [1, 10, 100] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tradewind"))
            .arg(&file.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        // Small enough for the pipe, and more than it gets to run.
        let script = "INSERT INTO t VALUES (1, 'text');\n".repeat(1500);
        let writer = std::thread::spawn(move || {
            // This fails when the shell is killed first.
            let _ = stdin.write_all(script.as_bytes());
            stdin
        });
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        for _ in 0..replies {
            line.clear();
            stdout.read_line(&mut line).unwrap();
            assert_eq!(line, "Inserted 1 row.\n");
        }
        child.kill().unwrap();
        child.wait().unwrap();
        drop(writer.join().unwrap());
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).unwrap();
        confirmed += replies + rest.lines().count();

        let (output, errors, success) = shell(&file.0, "SELECT id FROM t;");
        assert!(success, "{errors}");
        // Subtract the heading, the rule and the count.
        let found = output.lines().count() - 3;
        // One more may have been committed but not confirmed yet.
        assert!(
            found == confirmed || found == confirmed + 1,
            "found {found} rows, but {confirmed} were confirmed"
        );
        confirmed = found;
    }
}

#[test]
fn a_program_waits_for_the_transaction_of_another() {
    let file = TempFile::new("waits");
    shell(&file.0, &format!("{CREATE}{}", insert(2)));
    let mut first = Command::new(env!("CARGO_BIN_EXE_tradewind"))
        .arg(&file.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = first.stdin.take().unwrap();
    let mut output = BufReader::new(first.stdout.take().unwrap()).lines();
    input
        .write_all(b"BEGIN; UPDATE t SET name = 'first';\n")
        .unwrap();
    output.next().unwrap().unwrap();
    assert_eq!(output.next().unwrap().unwrap(), "Updated 2 rows.");

    std::thread::scope(|scope| {
        let script = "UPDATE t SET id = 7 WHERE id = 1; SELECT * FROM t;";
        let second = scope.spawn(|| shell(&file.0, script));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!second.is_finished());
        input.write_all(b"COMMIT;\n").unwrap();
        // It was run again, so it has both changes.
        let (output, errors, success) = second.join().unwrap();
        assert!(output.contains("0  | first\n7  | first\n"), "{output}");
        assert!(success, "{errors}");
    });
    drop(input);
    assert!(first.wait().unwrap().success());
}

#[test]
fn commands_of_the_shell() {
    let file = TempFile::new("commands");
    let script = "\
.tables
CREATE TABLE ports (id INTEGER PRIMARY KEY, name TEXT NOT NULL, a TEXT UNIQUE, UNIQUE (name, a));
CREATE TABLE b (x BOOLEAN);
CREATE UNIQUE INDEX by_x ON b (x);
CREATE INDEX by_name ON ports (a, name);
  .tables
.indexes
.schema PORTS
.schema
SELECT 1
.5;
";
    let (output, errors, success) = shell(&file.0, script);
    // The last one is a statement, in which a line can start with a dot.
    assert!(errors.contains("syntax error"), "{errors}");
    assert!(!success);
    let ports = "\
CREATE TABLE ports (
  id INTEGER PRIMARY KEY,
  name TEXT NOT NULL,
  a TEXT UNIQUE,
  UNIQUE (name, a)
);
CREATE INDEX by_name ON ports (a, name);
";
    let b = "CREATE TABLE b (\n  x BOOLEAN\n);\nCREATE UNIQUE INDEX by_x ON b (x);\n";
    let expected = format!(
        "Table created.\nTable created.\nIndex created.\nIndex created.\n\
         b\nports\nby_x\nby_name\n{ports}{b}{ports}"
    );
    assert_eq!(output, expected);

    // What it shows creates the same again.
    let copy = TempFile::new("commands-copy");
    let (output, errors, success) = shell(&copy.0, &format!("{ports}{b}.schema\n"));
    assert!(success, "{errors}");
    assert!(output.ends_with(&format!("{b}{ports}")), "{output}");

    for (script, message) in [
        (".table\n", "'.table' is not a command; .help lists them"),
        (".mode\n", "'.mode' is not a command; .help lists them"),
        (".schema c\n", "there is no table or view 'c'"),
        ("BEGIN;\n.quit\n", "the transaction was rolled back"),
    ] {
        let (output, errors, success) = shell(&file.0, &format!("{script}.tables\n"));
        assert!(errors.contains(message), "{errors}");
        assert!(!output.contains("ports") && !success, "{output}");
    }
    let script = "CREATE VIEW few AS SELECT 1 AS \"One\" FROM b LIMIT 2;\n.tables\n.schema FEW\nDROP VIEW few;\n";
    let (output, errors, success) = shell(&file.0, script);
    assert!(success, "{errors}");
    let sql = "CREATE VIEW few AS SELECT 1 AS \"One\" FROM b LIMIT 2;";
    let expected = format!("View created.\nb\nfew\nports\n{sql}\nView dropped.\n");
    assert_eq!(output, expected);
    let (output, errors, success) = shell(&file.0, ".help\n.quit\nnonsense;\n");
    assert!(output.contains(".schema [name]") && success, "{errors}");
}

#[test]
fn rows_can_be_printed_as_csv() {
    let file = TempFile::new("csv");
    let script = "\
CREATE TABLE t (id INTEGER, name TEXT, ok BOOLEAN);
INSERT INTO t VALUES (1, 'a,\"b\"', TRUE), (2, '', NULL), (3, 'two
lines', FALSE) RETURNING id;
.mode csv
SELECT *, 'x, y' FROM t ORDER BY id;
DELETE FROM t WHERE id > 1;
UPDATE t SET name = 'é' RETURNING name;
SELECT * FROM t WHERE id > 5;
.mode table
SELECT id FROM t;
";
    let (output, errors, success) = shell(&file.0, script);
    assert!(success, "{errors}");
    let expected = "\
Table created.
id
--
1
2
3
(3 rows)
id,name,ok,\"'x, y'\"
1,\"a,\"\"b\"\"\",TRUE,\"x, y\"
2,\"\",,\"x, y\"
3,\"two
lines\",FALSE,\"x, y\"
name
é
id,name,ok
id
--
1
(1 row)
";
    assert_eq!(output, expected);

    let script = "BEGIN;\nSELECT 1 AS n;\nSELECT 1 / id, id FROM t;\nSELEC;\nSELECT 2;\n";
    let run = |script: &str| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tradewind"))
            .args(["--csv", "--"])
            .arg(&file.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let result = run(script);
    assert!(!result.status.success());
    assert_eq!(result.stdout, b"n\n1\n1 / id,id\n1,1\n");
    assert!(result.stderr.starts_with(b"syntax error"));
}
