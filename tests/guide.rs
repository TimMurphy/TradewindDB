//! What is in the code blocks of docs/guide.md, one after the other, and the examples of
//! docs/sql.md, which are run in the shell.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use tradewinddb::Database;
use tradewinddb::Error;
use tradewinddb::Options;
use tradewinddb::Prepared;
use tradewinddb::QueryResult;
use tradewinddb::{Date, Decimal};

/// A test fails if a block of the guide isn't in this.
fn program() -> Result<(), Error> {
    let mut db = Database::open("ports.tradewind")?;

    db.execute(
        "CREATE TABLE ports (name TEXT PRIMARY KEY, depth INTEGER, ships INTEGER DEFAULT 0)",
    )?;
    let result =
        db.execute("INSERT INTO ports (name, depth) VALUES ('Lisbon', 17), ('Macau', 4)")?;
    assert_eq!(result, QueryResult::Inserted(2));

    db.execute_script(
        "CREATE TABLE ships (name TEXT NOT NULL, port TEXT REFERENCES ports);
         CREATE INDEX ships_by_port ON ships (port);",
    )?;

    let name = "Saint John's";
    let insert = "INSERT INTO ports (name, depth) VALUES (?, ?)";
    db.execute_with(insert, &[name.into(), 9.into()])?;

    let insert = Prepared::new("INSERT INTO ships VALUES (?, ?)")?;
    for ship in ["Aurora", "Borealis", "Cutty Sark"] {
        db.execute_with(&insert, &[ship.into(), "Lisbon".into()])?;
    }

    let sql = "SELECT name, depth FROM ports WHERE depth > ? ORDER BY name";
    for row in db.query(sql, &[5.into()])? {
        let row = row?;
        let name: String = row.get("name")?;
        let depth: Option<i64> = row.get("depth")?;
        println!("{name}: {depth:?}");
    }

    db.execute("CREATE TABLE log (id INTEGER GENERATED ALWAYS AS IDENTITY, entry TEXT)")?;
    let insert = "INSERT INTO log (entry) VALUES ('opened') RETURNING id";
    let row = db
        .query(insert, &[])?
        .next()
        .expect("one row was inserted")?;
    let id: i64 = row.get(0)?;
    assert_eq!(id, 1);

    let price: Decimal = "12.50".parse()?;
    let day = Date::new(2027, 1, 31).expect("there is such a day");
    assert_eq!(format!("{price} on {day}"), "12.50 on 2027-01-31");

    db.transaction(|db| {
        db.execute("UPDATE ports SET ships = ships - 1 WHERE name = 'Lisbon'")?;
        db.execute("UPDATE ports SET ships = ships + 1 WHERE name = 'Macau'")?;
        Ok::<_, Error>(())
    })?;

    match db.execute("INSERT INTO ports (name) VALUES ('Lisbon')") {
        Err(Error::Constraint(message)) => println!("{message}"),
        other => panic!("Lisbon should have been there, but this returned {other:?}"),
    }

    let mut reader = Options::new()
        .read_only(true)
        .cache_size(64 << 20)
        .open("ports.tradewind")?;
    assert!(matches!(
        reader.execute("DELETE FROM log"),
        Err(Error::ReadOnly)
    ));

    let interrupter = db.interrupter();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(5));
        interrupter.interrupt();
    });

    db.back_up("backup.tradewind")?;

    for problem in db.check()? {
        println!("{problem}");
    }

    let problems = db.dump(std::fs::File::create("ports.sql")?)?;
    let mut copy = Database::open("copy.tradewind")?;
    copy.execute_script(&std::fs::read_to_string("ports.sql")?)?;

    copy.compact()?;
    assert_eq!(problems, []);
    assert_eq!(copy.tables()?, db.tables()?);
    copy.execute("DELETE FROM log")?;
    Ok(())
}

fn text_of(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name);
    // Git can change the ends of lines on Windows.
    std::fs::read_to_string(path).unwrap().replace("\r\n", "\n")
}

/// The blocks of code in a language, and the text of the block right after each, if that is
/// what it prints.
fn blocks<'t>(text: &'t str, language: &str) -> Vec<(&'t str, Option<&'t str>)> {
    let start = format!("```{language}\n");
    let parts = text.split(&start[..]).skip(1);
    let blocks = parts.map(|part| {
        let (code, rest) = part.split_once("```\n").unwrap();
        let printed = rest.strip_prefix("\n```text\n");
        (
            code,
            printed.map(|rest| rest.split_once("```\n").unwrap().0),
        )
    });
    blocks.collect()
}

#[test]
fn the_guide_is_right() {
    let this = text_of("tests/guide.rs");
    let guide = text_of("docs/guide.md") + &text_of("README.md");
    let lines = |text: &str| -> Vec<String> {
        let lines = text.lines().map(|line| line.trim().to_string());
        lines.filter(|line| !line.is_empty()).collect()
    };
    let this = lines(&this).join("\n");
    let blocks = blocks(&guide, "rust");
    assert!(blocks.len() > 15);
    // The declarations are all at the start here, and the README leaves out some parts.
    let uses = |text: &str| text.starts_with("use ");
    for part in blocks.iter().flat_map(|(code, _)| code.split("\n\n")) {
        let part = lines(part);
        let is_there = match part.iter().all(|line| uses(line)) {
            true => part.iter().all(|line| this.contains(line)),
            false => this.contains(&part.join("\n")),
        };
        assert!(is_there, "this isn't in the test:\n{}", part.join("\n"));
    }

    let folder = std::env::temp_dir().join(format!("tradewind-guide-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    let before = std::env::current_dir().unwrap();
    std::env::set_current_dir(&folder).unwrap();
    let result = program();
    std::env::set_current_dir(before).unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    result.unwrap();
}

/// Runs SQL in the shell, and returns what that prints.
fn run(path: &PathBuf, sql: &str) -> String {
    let mut shell = Command::new(env!("CARGO_BIN_EXE_tradewind"))
        .arg(path)
        // The other test changes that of this process.
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    shell
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let output = shell.wait_with_output().unwrap();
    assert!(output.status.success(), "this failed: {sql}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn the_sql_reference_is_right() {
    let name = format!("tradewind-reference-{}.tradewind", std::process::id());
    let path = std::env::temp_dir().join(name);
    let _ = std::fs::remove_file(&path);
    let text = text_of("docs/sql.md");
    let blocks = blocks(&text, "sql");
    assert!(blocks.len() > 15);
    for (sql, expected) in blocks {
        assert_eq!(run(&path, sql), expected.unwrap(), "{sql}");
    }
    std::fs::remove_file(&path).unwrap();
}
