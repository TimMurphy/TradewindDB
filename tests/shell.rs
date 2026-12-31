//! Tests of the `tradewind` shell, with its input piped in.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Runs the shell. Returns its output, its errors and whether it succeeded.
fn shell(path: &PathBuf, input: &str) -> (String, String, bool) {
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
    let name = format!("tradewind-shell-{}.db", std::process::id());
    let path = std::env::temp_dir().join(name);
    let _ = std::fs::remove_file(&path);

    let script = "\
-- Semicolons in comments; and strings don't end a statement.
CREATE TABLE t (id INTEGER, -- the id; it's a number
                name TEXT);
INSERT INTO t VALUES (1, 'a;b'), (2, 'it''s; -- fine'); ;
SELECT * FROM t WHERE id = 1; SELECT name FROM t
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
    assert_eq!(shell(&path, script), (expected.into(), String::new(), true));

    // A new process finds the data, and stops at the first error.
    let script = "SELECT id FROM t WHERE id > 1;\nSELECT\n  * FORM t;\nSELECT id FROM t;";
    let expected = "id\n--\n2\n(1 row)\n";
    let error = "syntax error at line 2, column 5: expected FROM, found 'form'\n";
    assert_eq!(shell(&path, script), (expected.into(), error.into(), false));

    std::fs::remove_file(&path).unwrap();
}
