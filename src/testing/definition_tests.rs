//! Changes definitions and rows at random, and compares the database with a
//! simple model of it.

use std::collections::BTreeMap;

use super::Random;
use super::sim_disk::SimDisk;
use crate::changes::tests::check_indexes;
use crate::value::Value;
use crate::{Database, Error, QueryResult};

#[derive(Debug, Clone)]
struct Column {
    name: String,
    is_text: bool,
    not_null: bool,
    unique: bool,
    default: Value,
}

#[derive(Debug, Clone, Default)]
struct Table {
    columns: Vec<Column>,
    rows: Vec<Vec<Value>>,
    /// The names of indexes, and their columns.
    indexes: BTreeMap<String, String>,
}

impl Table {
    /// Whether the rows follow the rules of the columns.
    fn is_allowed(&self) -> bool {
        self.columns.iter().enumerate().all(|(place, column)| {
            let values = || self.rows.iter().map(|row| &row[place]);
            let mut filled: Vec<_> = values().filter(|value| **value != Value::Null).collect();
            let has_null = filled.len() < self.rows.len();
            filled.sort_by(|a, b| order(a).cmp(&order(b)));
            !(column.not_null && has_null
                || column.unique && filled.windows(2).any(|pair| pair[0] == pair[1]))
        })
    }
}

/// Puts rows in some order.
fn order(value: &Value) -> (i64, &str) {
    match value {
        Value::Integer(number) => (*number, ""),
        Value::Text(text) => (-1, text),
        _ => (-2, ""),
    }
}

type Model = BTreeMap<String, Table>;

const NAMES: &[&str] = &["a", "b", "c", "\"order\"", "\"x y\""];

/// One of the names, and how it is without quotes.
fn name(random: &mut Random) -> (&'static str, String) {
    let name = NAMES[random.below(NAMES.len() as u64) as usize];
    (name, name.replace('"', ""))
}

fn quoted(name: &str) -> String {
    format!("\"{name}\"")
}

fn value(random: &mut Random, is_text: bool) -> Value {
    match random.below(8) {
        0 => Value::Null,
        _ if !is_text => Value::Integer(random.below(40) as i64),
        1 => {
            let length = 300 + random.below(3000) as usize;
            Value::Text(random.noise(length))
        }
        _ => Value::Text(format!("t{}", random.below(40))),
    }
}

fn literal(value: &Value) -> String {
    match value {
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        value => value.to_string(),
    }
}

/// Adds a random column, and returns its definition.
fn column(random: &mut Random, name: &(&str, String), table: &mut Table) -> String {
    let is_text = random.below(2) == 0;
    let mut default = match random.below(2) {
        0 => Value::Null,
        _ => value(random, is_text),
    };
    if matches!(&default, Value::Text(text) if text.len() > 400) {
        // It has to fit in the catalog.
        default = Value::Text("d".repeat(400));
    }
    let column = Column {
        name: name.1.clone(),
        is_text,
        not_null: random.below(4) == 0,
        unique: random.below(5) == 0,
        default,
    };
    let data_type = if is_text { "TEXT" } else { "INTEGER" };
    let mut sql = format!("{} {data_type}", name.0);
    if column.default != Value::Null || random.below(4) == 0 {
        sql += &format!(" DEFAULT {}", literal(&column.default));
    }
    if column.not_null {
        sql += " NOT NULL";
    }
    if column.unique {
        sql += " UNIQUE";
    }
    table.columns.push(column);
    sql
}

/// Makes up a statement, and does in the model what it should do. Returns `None`
/// if it should fail.
fn statement(random: &mut Random, model: &Model, open: bool) -> Option<(String, Option<Model>)> {
    let mut new = model.clone();
    let count = model.len().max(1) as u64;
    let chosen = model.keys().nth(random.below(count) as usize).cloned();
    let kind = random.below(40);
    let Some(chosen) = chosen.filter(|_| kind != 0) else {
        let name = name(random);
        let mut table = Table::default();
        let mut columns = Vec::new();
        for place in 0..1 + random.below(3) {
            let name = NAMES[place as usize];
            let name = (name, name.replace('"', ""));
            columns.push(column(random, &name, &mut table));
        }
        let sql = format!("CREATE TABLE {} ({})", name.0, columns.join(", "));
        let exists = new.insert(name.1, table).is_some();
        return Some((sql, (!exists).then_some(new)));
    };
    let table = new.get_mut(&chosen).unwrap();
    let sql_name = quoted(&chosen);
    let place = random.below(table.columns.len() as u64) as usize;
    let old = table.columns[place].name.clone();
    let has_index = |name: &str| model.values().any(|t| t.indexes.contains_key(name));
    let (sql, works) = match kind {
        1 => {
            new.remove(&chosen);
            (format!("DROP TABLE {sql_name}"), true)
        }
        2 | 3 => {
            let name = name(random);
            let table = new.remove(&chosen).unwrap();
            let sql = format!("ALTER TABLE {sql_name} RENAME TO {}", name.0);
            let exists = model.contains_key(&name.1);
            new.insert(name.1, table);
            (sql, !exists)
        }
        4 | 5 => {
            let name = name(random);
            let exists = table.columns.iter().any(|column| column.name == name.1);
            for column in table.indexes.values_mut().filter(|column| **column == old) {
                column.clone_from(&name.1);
            }
            let sql = format!(
                "ALTER TABLE {sql_name} RENAME COLUMN {} TO {}",
                quoted(&old),
                name.0
            );
            table.columns[place].name = name.1;
            (sql, !exists)
        }
        6..=8 => {
            let name = name(random);
            let exists = table.columns.iter().any(|column| column.name == name.1);
            let definition = column(random, &name, table);
            let column = table.columns.last().unwrap();
            let needs_value = column.not_null && column.default == Value::Null;
            let needs_no_rows = column.unique || needs_value;
            if open && needs_no_rows && table.rows.is_empty() {
                // Rows that the transaction has deleted count too.
                return None;
            }
            let works = !exists && (table.rows.is_empty() || !needs_no_rows);
            let default = column.default.clone();
            for row in &mut table.rows {
                row.push(default.clone());
            }
            (format!("ALTER TABLE {sql_name} ADD {definition}"), works)
        }
        9 | 10 => {
            let is_used = table.indexes.values().any(|column| *column == old);
            let works = !is_used && !table.columns[place].unique && table.columns.len() > 1;
            table.columns.remove(place);
            for row in &mut table.rows {
                row.remove(place);
            }
            let sql = format!("ALTER TABLE {sql_name} DROP COLUMN {}", quoted(&old));
            (sql, works)
        }
        11 | 12 if !open => {
            let name = name(random);
            let exists = has_index(&name.1);
            // Large values don't fit in an index.
            let fits = !table.columns[place].is_text
                || table.rows.iter().all(|row| match &row[place] {
                    Value::Text(text) => text.len() < 200,
                    _ => true,
                });
            if !fits {
                return None;
            }
            let sql = format!("CREATE INDEX {} ON {sql_name} ({})", name.0, quoted(&old));
            table.indexes.insert(name.1, old);
            (sql, !exists)
        }
        13 => {
            let name = name(random);
            let found = new.values_mut().find_map(|t| t.indexes.remove(&name.1));
            (format!("DROP INDEX {}", name.0), found.is_some())
        }
        14 => {
            let (name, other) = (name(random), name(random));
            let works = has_index(&name.1) && !has_index(&other.1);
            for table in new.values_mut() {
                if let Some(column) = table.indexes.remove(&name.1) {
                    table.indexes.insert(other.1.clone(), column);
                }
            }
            let sql = format!("ALTER INDEX {} RENAME TO {}", name.0, other.0);
            (sql, works)
        }
        15 | 16 => {
            let old = value(random, table.columns[place].is_text);
            let column = &table.columns[place].name;
            let sql = format!(
                "DELETE FROM {sql_name} WHERE {} = {}",
                quoted(column),
                literal(&old)
            );
            table
                .rows
                .retain(|row| old == Value::Null || row[place] != old);
            (sql, true)
        }
        17..=24 => {
            let wanted = value(random, table.columns[place].is_text);
            let changed = random.below(table.columns.len() as u64) as usize;
            let column = &table.columns[changed];
            let set = match random.below(4) {
                0 => column.default.clone(),
                _ => value(random, column.is_text),
            };
            let sql = format!(
                "UPDATE {sql_name} SET {} = {} WHERE {} = {}",
                quoted(&column.name),
                if set == column.default {
                    "DEFAULT".into()
                } else {
                    literal(&set)
                },
                quoted(&table.columns[place].name),
                literal(&wanted)
            );
            for row in &mut table.rows {
                if wanted != Value::Null && row[place] == wanted {
                    row[changed] = set.clone();
                }
            }
            (sql, table.is_allowed())
        }
        _ => {
            let (mut names, mut values, mut row) = (Vec::new(), Vec::new(), Vec::new());
            for column in &table.columns {
                if random.below(4) == 0 {
                    row.push(column.default.clone());
                    continue;
                }
                let value = value(random, column.is_text);
                names.push(quoted(&column.name));
                values.push(literal(&value));
                row.push(value);
            }
            table.rows.push(row);
            let works = table.is_allowed();
            let sql = match values.len() {
                0 => format!("INSERT INTO {sql_name} DEFAULT VALUES"),
                // All of them, in order.
                n if n == table.columns.len() => {
                    format!("INSERT INTO {sql_name} VALUES ({})", values.join(", "))
                }
                _ => format!(
                    "INSERT INTO {sql_name} ({}) VALUES ({})",
                    names.join(", "),
                    values.join(", ")
                ),
            };
            (sql, works)
        }
    };
    // Whether a long text fits an index isn't what this is about.
    let has_long_key = new.values().any(|table| {
        let is_key = |column: &Column| {
            column.unique
                || table
                    .indexes
                    .values()
                    .any(|indexed| *indexed == column.name)
        };
        let keys = table.columns.iter().enumerate().filter(|(_, c)| is_key(c));
        let mut places = keys.map(|(place, _)| place);
        let is_long = |value: &Value| matches!(value, Value::Text(text) if text.len() > 200);
        places.any(|place| table.rows.iter().any(|row| is_long(&row[place])))
    });
    if has_long_key {
        return None;
    }
    Some((sql, works.then_some(new)))
}

/// Compares everything that there is with the model.
fn compare(db: &mut Database, model: &Model, random: &mut Random) {
    let tables = db.tables().unwrap();
    let names: Vec<_> = tables.iter().map(|table| &table.name).collect();
    assert_eq!(names, model.keys().collect::<Vec<_>>());
    for (info, table) in tables.iter().zip(model.values()) {
        let indexes: Vec<_> = info.indexes.iter().map(|index| &index.name).collect();
        assert_eq!(indexes, table.indexes.keys().collect::<Vec<_>>());
        let name = quoted(&info.name);
        let mut rows = |sql: &str| {
            let QueryResult::Rows { columns, rows } = db.execute(sql).unwrap() else {
                unreachable!()
            };
            (columns, sorted(rows))
        };
        let (columns, found) = rows(&format!("SELECT * FROM {name}"));
        let expected: Vec<_> = table.columns.iter().map(|column| &column.name).collect();
        assert_eq!(columns.iter().collect::<Vec<_>>(), expected);
        assert!(found == sorted(table.rows.clone()), "{name}");
        // Finds rows by an index, if there is one.
        let place = random.below(table.columns.len() as u64) as usize;
        let column = &table.columns[place];
        let wanted = value(random, column.is_text);
        let sql = format!(
            "SELECT t.*, {column} FROM {name} t WHERE {column} = {}",
            literal(&wanted),
            column = quoted(&column.name)
        );
        let mut expected = table.rows.clone();
        expected.retain(|row| wanted != Value::Null && row[place] == wanted);
        for row in &mut expected {
            row.push(wanted.clone());
        }
        assert!(rows(&sql).1 == sorted(expected), "{sql}");
    }
}

fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by(|a, b| {
        let keys = |row: &[Value]| {
            row.iter()
                .map(order)
                .map(|(n, t)| (n, t.to_string()))
                .collect::<Vec<_>>()
        };
        keys(a).cmp(&keys(b))
    });
    rows
}

#[test]
fn random_definitions_agree_with_a_model() {
    let (mut worked, mut failed) = (0, 0);
    for seed in 0..60 {
        let mut random = Random::new(seed);
        let disk = SimDisk::new();
        let open = || Database::open_on(Box::new(disk.clone())).unwrap();
        let mut db = open();
        let mut model = Model::new();
        // What there was at the start of the transaction.
        let mut before: Option<Model> = None;
        for _ in 0..150 {
            if random.below(12) == 0 {
                match before.take() {
                    None => {
                        db.execute("BEGIN").unwrap();
                        before = Some(model.clone());
                    }
                    Some(_) if random.below(3) > 0 => {
                        db.execute("COMMIT").unwrap();
                    }
                    Some(old) => {
                        db.execute("ROLLBACK").unwrap();
                        model = old;
                    }
                }
                compare(&mut db, &model, &mut random);
                if before.is_none() {
                    check_indexes(&mut db);
                    if random.below(3) == 0 {
                        db.close().unwrap();
                        db = open();
                        compare(&mut db, &model, &mut random);
                    }
                }
                continue;
            }
            let Some((sql, new)) = statement(&mut random, &model, before.is_some()) else {
                continue;
            };
            let result = db.execute(&sql);
            match new {
                Some(new) => {
                    assert!(result.is_ok(), "seed {seed}: {sql}: {result:?}");
                    model = new;
                    worked += 1;
                }
                None => {
                    let is_right = matches!(result, Err(Error::Semantic(_) | Error::Constraint(_)));
                    assert!(is_right, "seed {seed}: {sql}: {result:?}");
                    if let Some(old) = before.take() {
                        db.execute("ROLLBACK").unwrap();
                        model = old;
                    }
                    failed += 1;
                }
            }
            if random.below(4) == 0 {
                compare(&mut db, &model, &mut random);
            }
        }
    }
    assert!(worked > 3000 && failed > 500, "{worked} {failed}");
}
