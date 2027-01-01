//! Compares the speed of TradewindDB, SQLite and PostgreSQL. README.md says how, and what the
//! times mean.

#![forbid(unsafe_code)]

mod engines;
mod server;
mod work;

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use postgres::NoTls;
use postgres::error::SqlState;

use engines::{CACHE_MIB, Engine, STATEMENT_MIB};
use server::Server;
use work::Measured;

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

const HELP: &str = "\
Compares the speed of TradewindDB, SQLite and PostgreSQL.

Usage: cargo run --release -- [options]

  --rows <number>    How many rows the table has: 100000 unless given, at least 1000
  --rounds <number>  How often to measure everything, for the median: 3 unless given
  --dir <path>       Where to put the databases, to measure another disk
  --postgres <url>   Use this PostgreSQL server instead of starting one
  --no-postgres      Leave out PostgreSQL
  --help             Show this";

struct Args {
    rows: i64,
    rounds: usize,
    directory: PathBuf,
    url: Option<String>,
    postgres: bool,
}

/// `None` if only the help is wanted.
fn parse(mut args: impl Iterator<Item = String>) -> Result<Option<Args>> {
    let mut parsed = Args {
        rows: 100_000,
        rounds: 3,
        // Not the system's directory for temporary files, which is often in memory. Commits
        // would then cost nothing.
        directory: Path::new(env!("CARGO_MANIFEST_DIR")).join("target/databases"),
        url: None,
        postgres: true,
    };
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--rows" => parsed.rows = value()?.parse().map_err(|e| format!("--rows: {e}"))?,
            "--rounds" => parsed.rounds = value()?.parse().map_err(|e| format!("--rounds: {e}"))?,
            "--dir" => parsed.directory = value()?.into(),
            "--postgres" => parsed.url = Some(value()?),
            "--no-postgres" => parsed.postgres = false,
            "--help" => return Ok(None),
            _ => return Err(format!("unknown option {arg}. --help lists them").into()),
        }
    }
    if parsed.rows < 1000 || parsed.rounds == 0 {
        return Err("there have to be at least 1000 rows and one round".into());
    }
    if parsed.url.is_some() && !parsed.postgres {
        return Err("--postgres and --no-postgres don't go together".into());
    }
    Ok(Some(parsed))
}

/// Removes a directory with all that is in it when it is dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(path: PathBuf) -> Result<Scratch> {
        fs::create_dir_all(&path)?;
        Ok(Scratch(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tradewind,
    Sqlite,
    Postgres,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Tradewind => "TradewindDB",
            Kind::Sqlite => "SQLite",
            Kind::Postgres => "PostgreSQL",
        }
    }
}

fn main() {
    let result = parse(std::env::args().skip(1)).and_then(|args| match args {
        Some(args) => compare(&args),
        None => {
            println!("{HELP}");
            Ok(())
        }
    });
    if let Err(error) = result {
        eprintln!("Error: {}", explain(&*error));
        std::process::exit(1);
    }
}

/// An error with its causes. Those of `postgres` only say "db error" and the like themselves.
fn explain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        // Some errors already have the text of their cause in their own.
        if !text.contains(&cause_text) {
            text = format!("{text}: {cause_text}");
        }
        source = cause.source();
    }
    text
}

fn compare(args: &Args) -> Result<()> {
    if cfg!(debug_assertions) {
        eprintln!("These times mean little without --release.");
    }
    let scratch = Scratch::new(args.directory.join(std::process::id().to_string()))?;
    // Declared after the directory, so that the server stops before that is removed.
    let mut server = None;
    let config = match &args.url {
        Some(url) => Some(url.parse::<postgres::Config>()?),
        None if !args.postgres => None,
        None => match server::find_programs() {
            Some(programs) => {
                let started = Server::start(&programs, &scratch.0).map_err(|error| {
                    format!("{}\n--no-postgres leaves out PostgreSQL", explain(&*error))
                })?;
                Some(server.insert(started).config.clone())
            }
            None => {
                eprintln!("PostgreSQL is left out: none was found here. --help has other ways.");
                None
            }
        },
    };

    let mut kinds = vec![Kind::Tradewind, Kind::Sqlite];
    // Whether commits wait until the disk has them. All three do the same.
    let mut waits = true;
    println!("TradewindDB {}", tradewind_version());
    println!("SQLite {}", rusqlite::version());
    if let Some(config) = &config {
        if args.url.is_some() {
            offer_database(config).map_err(|error| format!("PostgreSQL: {}", explain(&*error)))?;
        }
        let about =
            about_postgres(config).map_err(|error| format!("PostgreSQL: {}", explain(&*error)))?;
        println!("PostgreSQL {}", about.0);
        waits = about.1;
        if !waits {
            println!(
                "This PostgreSQL server doesn't wait for the disk when it commits, so the others \
                 don't either."
            );
        }
        kinds.push(Kind::Postgres);
    }
    println!(
        "{} rows, median of {} rounds, {CACHE_MIB} MiB of cache and {STATEMENT_MIB} MiB for sorting\n",
        args.rows, args.rounds
    );

    // For each engine, its rounds.
    let mut results: Vec<Vec<Vec<Measured>>> = kinds.iter().map(|_| Vec::new()).collect();
    for round in 0..args.rounds {
        // Another one begins each time, in case one leaves work behind for the disk.
        for turn in 0..kinds.len() {
            let index = (round + turn) % kinds.len();
            let kind = kinds[index];
            eprintln!("Round {} of {}: {}", round + 1, args.rounds, kind.name());
            let files = Scratch::new(scratch.0.join("files"))?;
            let engine: Box<dyn Engine> = match (kind, &config) {
                (Kind::Tradewind, _) => Box::new(engines::Tradewind::new(&files.0, waits)),
                (Kind::Sqlite, _) => Box::new(engines::Sqlite::new(&files.0, waits)),
                (Kind::Postgres, Some(config)) => Box::new(engines::Postgres::new(config)?),
                (Kind::Postgres, None) => unreachable!("it is only in the list with a server"),
            };
            let done = work::run(&*engine, args.rows)
                .map_err(|error| format!("{}: {}", kind.name(), explain(&*error)))?;
            results[index].push(done);
        }
    }
    check(&kinds, &results)?;
    eprintln!();
    print(&kinds, &results);
    Ok(())
}

/// The version in the engine's own `Cargo.toml`.
fn tradewind_version() -> &'static str {
    include_str!("../../Cargo.toml")
        .lines()
        .find_map(|line| line.strip_prefix("version = "))
        .map_or("of an unknown version", |version| version.trim_matches('"'))
}

/// Asks whether to create the database if the server doesn't have it. It is an error if it is
/// still missing afterwards, or if there is nobody to ask.
fn offer_database(config: &postgres::Config) -> Result<()> {
    let Err(error) = config.connect(NoTls) else {
        return Ok(());
    };
    let can_ask = io::stdin().is_terminal() && io::stderr().is_terminal();
    if error.code() != Some(&SqlState::INVALID_CATALOG_NAME) || !can_ask {
        return Err(error.into());
    }
    // One has to be connected to some database to create another. Most servers have these.
    let connect = |name: &str| config.clone().dbname(name).connect(NoTls);
    let mut client = connect("postgres")
        .or_else(|_| connect("template1"))
        .map_err(|other| {
            let (error, other) = (explain(&error), explain(&other));
            format!("{error}\nIt can't be created from here either: {other}")
        })?;
    let name = match config.get_dbname() {
        Some(name) => name.to_owned(),
        // The server then takes the name of the user, which doesn't have to be given either.
        None => client
            .query_one("SELECT session_user::text", &[])?
            .try_get(0)?,
    };
    loop {
        eprint!("PostgreSQL has no database \"{name}\". Create it? [Y/n] ");
        io::stderr().flush()?;
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer)? == 0 {
            eprintln!();
            return Err(error.into());
        }
        match answer.trim().to_lowercase().as_str() {
            "" | "y" | "yes" => break,
            "n" | "no" => return Err(error.into()),
            _ => {}
        }
    }
    let quoted = name.replace('"', "\"\"");
    client
        .batch_execute(&format!("CREATE DATABASE \"{quoted}\""))
        .map_err(|error| format!("can't create the database: {}", explain(&error)))?;
    eprintln!("Created the database \"{name}\". It isn't removed at the end.");
    Ok(())
}

/// Describes the server, and says whether its commits wait until the disk has them.
fn about_postgres(config: &postgres::Config) -> Result<(String, bool)> {
    let mut client = config.connect(NoTls)?;
    let mut setting = |name: &str| -> Result<String> {
        Ok(client.query_one(&format!("SHOW {name}"), &[])?.try_get(0)?)
    };
    let version = setting("server_version")?;
    let mut settings = Vec::new();
    let mut waits = true;
    for name in ["shared_buffers", "work_mem", "fsync", "synchronous_commit"] {
        let value = setting(name)?;
        waits &= !(matches!(name, "fsync" | "synchronous_commit") && value == "off");
        settings.push(format!("{name} = {value}"));
    }
    Ok((format!("{version} ({})", settings.join(", ")), waits))
}

/// The times only mean something if all engines did the same.
fn check(kinds: &[Kind], results: &[Vec<Vec<Measured>>]) -> Result<()> {
    let expected = &results[0][0];
    for (kind, rounds) in kinds.iter().zip(results) {
        for (one, other) in rounds.iter().flat_map(|done| expected.iter().zip(done)) {
            if one.digest != other.digest {
                let (first, other) = (kinds[0].name(), kind.name());
                let name = &one.name;
                return Err(format!("{first} and {other} have different results: {name}").into());
            }
        }
    }
    Ok(())
}

/// Prints a table, which is also one in Markdown.
fn print(kinds: &[Kind], results: &[Vec<Vec<Measured>>]) {
    let mut header = vec!["Time for each".to_owned()];
    header.extend(kinds.iter().map(|kind| kind.name().to_owned()));
    header.extend(
        kinds[1..]
            .iter()
            .map(|kind| format!("Against {}", kind.name())),
    );
    let mut table = vec![header];
    for (index, measured) in results[0][0].iter().enumerate() {
        if measured.count == 0 {
            continue;
        }
        let times: Vec<f64> = results
            .iter()
            .map(|rounds| {
                let times = rounds.iter().map(|done| done[index].time).collect();
                median(times).as_secs_f64() / measured.count as f64
            })
            .collect();
        let mut line = vec![measured.name.clone()];
        line.extend(times.iter().map(|time| show(*time)));
        line.extend(times[1..].iter().map(|other| ratio(times[0], *other)));
        table.push(line);
    }
    let widths: Vec<usize> = (0..table[0].len())
        .map(|column| {
            let cells = table.iter().map(|line| line[column].chars().count());
            cells.max().unwrap_or(0)
        })
        .collect();
    for (number, line) in table.iter().enumerate() {
        let cells = line.iter().zip(&widths).enumerate();
        let cells: Vec<_> = cells
            .map(|(column, (cell, width))| match column {
                0 => format!("{cell:width$}"),
                _ => format!("{cell:>width$}"),
            })
            .collect();
        println!("| {} |", cells.join(" | "));
        if number == 0 {
            let dashes = widths.iter().enumerate().map(|(column, width)| {
                let end = if column == 0 { "-" } else { ":" };
                format!("{}{end}", "-".repeat(width - 1))
            });
            println!("| {} |", dashes.collect::<Vec<_>>().join(" | "));
        }
    }
}

fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    let middle = times.len() / 2;
    if times.len() % 2 == 1 {
        times[middle]
    } else {
        (times[middle - 1] + times[middle]) / 2
    }
}

fn show(seconds: f64) -> String {
    let (number, unit) = match seconds {
        ..1e-6 => (seconds * 1e9, "ns"),
        ..1e-3 => (seconds * 1e6, "µs"),
        _ => (seconds * 1e3, "ms"),
    };
    let decimals = if number < 10.0 { 1 } else { 0 };
    format!("{number:.decimals$} {unit}")
}

/// How TradewindDB does against another engine.
fn ratio(tradewind: f64, other: f64) -> String {
    let (ratio, word) = if tradewind <= other {
        (other / tradewind, "faster")
    } else {
        (tradewind / other, "slower")
    };
    if ratio < 1.05 {
        "about the same".to_owned()
    } else {
        format!("{ratio:.1}x {word}")
    }
}
