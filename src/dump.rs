//! Writes a database as the SQL statements that make the same one again.

use std::fmt::Write as _;
use std::hash::RandomState;
use std::io::Write;

use crate::catalog::{self, Catalog, Table};
use crate::check::{self, Problem, Problems, or_report};
use crate::decimal::MAX_DIGITS;
use crate::error::Result;
use crate::sql::ast::Identity;
use crate::sql::quoted;
use crate::storage::check::Pages;
use crate::storage::pager::Pager;
use crate::value::Value;

/// The most rows in one `INSERT`, which is a commit of its own when it is run.
const MOST_ROWS: usize = 1000;

/// No more rows are added to an `INSERT` that is as long as this.
const LONG: usize = 256 * 1024;

/// Writes everything in the snapshot that the pager has, which has this catalog. What can't
/// be read is left out, and returned.
///
/// Indexes come after the rows, because that is faster, and what the rows may not meet at the
/// end.
pub fn dump(pager: &mut Pager, catalog: &Catalog, output: &mut dyn Write) -> Result<Vec<Problem>> {
    let problems = Problems::default();
    let mut tables: Vec<_> = catalog.tables().collect();
    tables.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let mut pages = Pages::default();
    for table in &tables {
        write_table(pager, table, &mut pages, &problems, output)?;
    }
    for table in &tables {
        let indexes = table.indexes.iter().filter(|index| index.is_usable());
        let mut indexes: Vec<_> = indexes.filter_map(|i| table.index_sql(i)).collect();
        indexes.sort_unstable();
        for sql in indexes {
            writeln!(output, "{sql};")?;
        }
    }
    for view in catalog.views() {
        writeln!(output, "{};", view.sql(catalog))?;
    }
    let rules = tables.iter().map(|table| table.late_rules(catalog));
    let (foreign_keys, checks): (Vec<_>, Vec<_>) = rules.unzip();
    for sql in foreign_keys.iter().flatten() {
        writeln!(output, "{sql};")?;
    }
    for (number, sql) in checks.iter().flatten().enumerate() {
        if number == 0 {
            let message = "These depend on the time, so rows that met them may not any more:";
            writeln!(output, "-- {message}")?;
        }
        writeln!(output, "{sql};")?;
    }
    let problems = problems.into_inner();
    if !problems.is_empty() {
        writeln!(
            output,
            "-- The database is damaged. This may not be all of it:"
        )?;
    }
    for problem in &problems {
        // It can have names with line breaks.
        writeln!(output, "-- {}", problem.message.replace('\n', " "))?;
    }
    Ok(problems)
}

fn write_table(
    pager: &mut Pager,
    table: &Table,
    pages: &mut Pages,
    problems: &Problems,
    output: &mut dyn Write,
) -> Result<()> {
    let report = |message| problems.add(Some(table), None, message);
    let last = match table.identity() {
        Some(_) => or_report(catalog::read_last_number(pager, table), &report)?,
        None => None,
    };
    writeln!(output, "{};", table.sql_to_fill(last.unwrap_or(0)))?;

    let places = table.columns.iter().enumerate();
    let places = places.filter(|(_, column)| !column.is_dropped());
    let places: Vec<_> = places.map(|(place, _)| place).collect();
    let overriding = match table.identity() {
        Some(place) if table.columns[place].identity == Some(Identity::Always) => {
            " OVERRIDING SYSTEM VALUE"
        }
        _ => "",
    };
    let start = format!(
        "INSERT INTO {} ({}){overriding} VALUES",
        quoted(&table.name),
        table.names_of(&places)
    );
    let (mut sql, mut count) = (String::new(), 0);
    let hasher = RandomState::new();
    pages.walk(pager, table.root, &report, &mut |pager, id: u64, cell| {
        pager.interrupter().check()?;
        let row = check::read_row(pager, table, cell, &mut Default::default(), &hasher);
        let in_row = |message| report(format!("the row with the internal number {id}: {message}"));
        let Some(row) = or_report(row, &in_row)? else {
            return Ok(());
        };
        sql.push_str(if count == 0 { &start } else { "," });
        sql.push_str("\n(");
        for (number, &place) in places.iter().enumerate() {
            if number > 0 {
                sql.push_str(", ");
            }
            write_literal(&mut sql, &row[place]);
        }
        sql.push(')');
        count += 1;
        if count == MOST_ROWS || sql.len() >= LONG {
            sql.push_str(";\n");
            output.write_all(sql.as_bytes())?;
            sql.clear();
            count = 0;
        }
        Ok(())
    })?;
    if count > 0 {
        sql.push_str(";\n");
        output.write_all(sql.as_bytes())?;
    }
    Ok(())
}

/// Writes a value as it is in a statement.
fn write_literal(sql: &mut String, value: &Value) {
    let result = match value {
        Value::Text(text) => write!(sql, "'{}'", text.replace('\'', "''")),
        Value::Date(date) => write!(sql, "DATE '{date}'"),
        Value::Timestamp(time) => write!(sql, "TIMESTAMP '{time}'"),
        Value::Real(real) => {
            let text = format!("{real:?}");
            // Without an exponent, it would be a DECIMAL.
            let exponent = if text.contains('e') { "" } else { "e0" };
            write!(sql, "{text}{exponent}")
        }
        Value::Decimal(decimal) => {
            let text = decimal.to_string();
            // Without a point, it would be an INTEGER, which may be too small for it.
            match text.contains('.') || text.parse::<i64>().is_ok() {
                true => write!(sql, "{text}"),
                false => write!(sql, "CAST('{text}' AS DECIMAL({MAX_DIGITS}))"),
            }
        }
        Value::Null | Value::Integer(_) | Value::Blob(_) | Value::Boolean(_) => {
            write!(sql, "{value}")
        }
    };
    result.expect("a String takes everything");
}
