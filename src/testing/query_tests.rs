//! Compares random queries with a simple model.
//!
//! Each random expression is made twice: as SQL, and as a function that
//! calculates it in the plainest way. The model then does what the query says,
//! one step after the other, with lists of rows.

use std::cmp::Ordering;
use std::rc::Rc;

use crate::testing::Random;
use crate::testing::sim_disk::SimDisk;
use crate::{Database, QueryResult, Value};

type Row = Vec<Value>;

type Evaluate = dyn Fn(&[Value]) -> Value;

/// An expression in SQL, and a function with its value for a row.
#[derive(Clone)]
struct Expr {
    sql: String,
    value: Rc<Evaluate>,
}

fn expr(sql: String, value: impl Fn(&[Value]) -> Value + 'static) -> Expr {
    Expr {
        sql,
        value: Rc::new(value),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Type {
    Integer,
    Text,
    Boolean,
}

const TYPES: [Type; 3] = [Type::Integer, Type::Text, Type::Boolean];

/// The columns of the table, by their type.
fn column(kind: Type, random: &mut Random) -> Expr {
    let (name, index) = match kind {
        Type::Integer => [("id", 0), ("a", 1)][random.below(2) as usize],
        Type::Text => ("b", 2),
        Type::Boolean => ("c", 3),
    };
    expr(name.into(), move |row| row[index].clone())
}

fn literal(kind: Type, random: &mut Random) -> Value {
    if random.below(8) == 0 {
        return Value::Null;
    }
    match kind {
        Type::Integer => Value::Integer(random.below(9) as i64 - 3),
        Type::Text => {
            Value::Text(["", "a", "B", "ab", "aB_", "é"][random.below(6) as usize].into())
        }
        Type::Boolean => Value::Boolean(random.below(2) == 0),
    }
}

fn quoted(value: &Value) -> String {
    match value {
        Value::Text(text) => format!("'{text}'"),
        other => other.to_string(),
    }
}

fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Integer(i) => Some(*i),
        Value::Null => None,
        other => panic!("{other:?} isn't an integer"),
    }
}

fn text(value: &Value) -> Option<&str> {
    match value {
        Value::Text(text) => Some(text),
        Value::Null => None,
        other => panic!("{other:?} isn't a text"),
    }
}

fn truth(value: &Value) -> Option<bool> {
    match value {
        Value::Boolean(b) => Some(*b),
        Value::Null => None,
        other => panic!("{other:?} isn't a boolean"),
    }
}

fn from_integer(value: Option<i64>) -> Value {
    value.map_or(Value::Null, Value::Integer)
}

fn from_text(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::Text)
}

fn from_truth(value: Option<bool>) -> Value {
    value.map_or(Value::Null, Value::Boolean)
}

/// `NULL` comes first.
fn order(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
        (Value::Text(a), Value::Text(b)) => a.cmp(b),
        (Value::Boolean(a), Value::Boolean(b)) => a.cmp(b),
        (a, b) => (*a != Value::Null).cmp(&(*b != Value::Null)),
    }
}

fn is_null(value: &Value) -> bool {
    *value == Value::Null
}

/// What a comparison says, or `None` if one of the values is `NULL`.
fn compare(a: &Value, b: &Value, op: &str) -> Option<bool> {
    if is_null(a) || is_null(b) {
        return None;
    }
    let order = order(a, b);
    Some(match op {
        "=" => order.is_eq(),
        "<>" => order.is_ne(),
        "<" => order.is_lt(),
        "<=" => order.is_le(),
        ">" => order.is_gt(),
        ">=" => order.is_ge(),
        _ => unreachable!(),
    })
}

fn and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn not(a: Option<bool>) -> Option<bool> {
    a.map(|a| !a)
}

fn or(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    not(and(not(a), not(b)))
}

/// A random expression. Its leaves are literals and what `leaf` returns.
fn random_expr(
    kind: Type,
    depth: u32,
    random: &mut Random,
    leaf: &dyn Fn(Type, &mut Random) -> Expr,
) -> Expr {
    if depth == 0 || random.below(4) == 0 {
        if random.below(3) > 0 {
            return leaf(kind, random);
        }
        let value = literal(kind, random);
        return expr(quoted(&value), move |_| value.clone());
    }
    let mut make = |kind| random_expr(kind, depth - 1, random, leaf);
    match kind {
        Type::Integer => {
            let (x, y) = (make(Type::Integer), make(Type::Integer));
            let (text_operand, condition) = (make(Type::Text), make(Type::Boolean));
            let (p, q) = (x.value.clone(), y.value.clone());
            let both = move |row: &[Value], f: fn(i64, i64) -> i64| {
                let (a, b) = (integer(&p(row)), integer(&q(row)));
                from_integer(a.zip(b).map(|(a, b)| f(a, b)))
            };
            let (sql_x, sql_y) = (&x.sql, &y.sql);
            match random.below(9) {
                0 => expr(format!("({sql_x} + {sql_y})"), move |row| {
                    both(row, |a, b| a + b)
                }),
                1 => expr(format!("({sql_x} - {sql_y})"), move |row| {
                    both(row, |a, b| a - b)
                }),
                2 => expr(format!("({sql_x} * {sql_y})"), move |row| {
                    both(row, |a, b| a * b)
                }),
                3 => expr(format!("-({sql_x})"), move |row| {
                    from_integer(integer(&(x.value)(row)).map(|a| -a))
                }),
                4 => expr(format!("ABS({sql_x})"), move |row| {
                    from_integer(integer(&(x.value)(row)).map(i64::abs))
                }),
                5 => expr(format!("LENGTH({})", text_operand.sql), move |row| {
                    from_integer(text(&(text_operand.value)(row)).map(|t| t.chars().count() as i64))
                }),
                6 => {
                    let divisor = [-3, 2, 5][random.below(3) as usize];
                    expr(format!("({sql_x} / {divisor})"), move |row| {
                        from_integer(integer(&(x.value)(row)).map(|a| a / divisor))
                    })
                }
                7 => {
                    let divisor = [-3, 2, 5][random.below(3) as usize];
                    expr(format!("({sql_x} % {divisor})"), move |row| {
                        from_integer(integer(&(x.value)(row)).map(|a| a % divisor))
                    })
                }
                _ => case(condition, x, y),
            }
        }
        Type::Text => {
            let (x, y, condition) = (make(Type::Text), make(Type::Text), make(Type::Boolean));
            let (start, length) = (random.below(4) as i64, random.below(3) as i64);
            match random.below(6) {
                0 => expr(format!("({} || {})", x.sql, y.sql), move |row| {
                    let (a, b) = ((x.value)(row), (y.value)(row));
                    from_text(text(&a).zip(text(&b)).map(|(a, b)| format!("{a}{b}")))
                }),
                1 => expr(format!("UPPER({})", x.sql), move |row| {
                    from_text(text(&(x.value)(row)).map(str::to_ascii_uppercase))
                }),
                2 => expr(format!("LOWER({})", x.sql), move |row| {
                    from_text(text(&(x.value)(row)).map(str::to_ascii_lowercase))
                }),
                3 => expr(
                    format!("SUBSTR({}, {start}, {length})", x.sql),
                    move |row| {
                        from_text(text(&(x.value)(row)).map(|text| {
                            let places = text.chars().zip(1..);
                            let inside =
                                places.filter(|(_, place)| (start..start + length).contains(place));
                            inside.map(|(c, _)| c).collect()
                        }))
                    },
                ),
                4 => expr(format!("COALESCE({}, {})", x.sql, y.sql), move |row| {
                    let first = (x.value)(row);
                    if is_null(&first) {
                        (y.value)(row)
                    } else {
                        first
                    }
                }),
                _ => case(condition, x, y),
            }
        }
        Type::Boolean => random_condition(depth, random, leaf),
    }
}

fn case(condition: Expr, x: Expr, y: Expr) -> Expr {
    let sql = format!(
        "CASE WHEN {} THEN {} ELSE {} END",
        condition.sql, x.sql, y.sql
    );
    expr(sql, move |row| match truth(&(condition.value)(row)) {
        Some(true) => (x.value)(row),
        _ => (y.value)(row),
    })
}

fn random_condition(
    depth: u32,
    random: &mut Random,
    leaf: &dyn Fn(Type, &mut Random) -> Expr,
) -> Expr {
    let kind = TYPES[random.below(3) as usize];
    let mut make = |kind| random_expr(kind, depth - 1, random, leaf);
    let (x, y, z) = (make(kind), make(kind), make(kind));
    let (p, q) = (make(Type::Boolean), make(Type::Boolean));
    let word = make(Type::Text);
    let op = ["=", "=", "<>", "<", "<=", ">", ">="][random.below(7) as usize];
    let negated = random.below(2) == 0;
    let maybe_not = if negated { "NOT " } else { "" };
    let turn = move |truth: Option<bool>| from_truth(if negated { not(truth) } else { truth });
    match random.below(9) {
        0..=2 => expr(format!("({} {op} {})", x.sql, y.sql), move |row| {
            from_truth(compare(&(x.value)(row), &(y.value)(row), op))
        }),
        3 => expr(format!("({} AND {})", p.sql, q.sql), move |row| {
            from_truth(and(truth(&(p.value)(row)), truth(&(q.value)(row))))
        }),
        4 => expr(format!("({} OR {})", p.sql, q.sql), move |row| {
            from_truth(or(truth(&(p.value)(row)), truth(&(q.value)(row))))
        }),
        5 => expr(format!("({} IS {maybe_not}NULL)", x.sql), move |row| {
            turn(Some(is_null(&(x.value)(row))))
        }),
        6 => expr(
            format!("({} {maybe_not}IN ({}, {}))", x.sql, y.sql, z.sql),
            move |row| {
                let is = |other: &Expr| compare(&(x.value)(row), &(other.value)(row), "=");
                turn(or(is(&y), is(&z)))
            },
        ),
        7 => expr(
            format!("({} {maybe_not}BETWEEN {} AND {})", x.sql, y.sql, z.sql),
            move |row| {
                let value = (x.value)(row);
                turn(and(
                    compare(&value, &(y.value)(row), ">="),
                    compare(&value, &(z.value)(row), "<="),
                ))
            },
        ),
        _ => expr(format!("({} {maybe_not}LIKE 'a%')", word.sql), move |row| {
            turn(text(&(word.value)(row)).map(|text| text.starts_with('a')))
        }),
    }
}

/// Makes a random aggregate, and a function that calculates it from the rows of
/// a group.
#[expect(clippy::type_complexity, reason = "only used in one place")]
fn random_aggregate(random: &mut Random) -> (Type, String, Box<dyn Fn(&[&Row]) -> Value>) {
    let function = ["COUNT", "SUM", "MIN", "MAX"][random.below(4) as usize];
    if function == "COUNT" && random.below(2) == 0 {
        let count = |rows: &[&Row]| Value::Integer(rows.len() as i64);
        return (Type::Integer, "COUNT(*)".into(), Box::new(count));
    }
    let kind = match function {
        "SUM" => Type::Integer,
        _ => TYPES[random.below(3) as usize],
    };
    let operand = random_expr(kind, 1, random, &column);
    let distinct = random.below(3) == 0;
    let sql = format!(
        "{function}({}{})",
        if distinct { "DISTINCT " } else { "" },
        operand.sql
    );
    let value = move |rows: &[&Row]| {
        let values = rows.iter().map(|row| (operand.value)(row));
        let mut values: Vec<_> = values.filter(|value| !is_null(value)).collect();
        values.sort_by(order);
        if distinct {
            values.dedup();
        }
        match function {
            "COUNT" => Value::Integer(values.len() as i64),
            "MIN" => values.first().cloned().unwrap_or(Value::Null),
            "MAX" => values.last().cloned().unwrap_or(Value::Null),
            _ if values.is_empty() => Value::Null,
            _ => Value::Integer(values.iter().filter_map(integer).sum()),
        }
    };
    let kind = if function == "COUNT" {
        Type::Integer
    } else {
        kind
    };
    (kind, sql, Box::new(value))
}

/// A random query, and its result according to the model. Without `ORDER BY`, the
/// rows can come in any order, for which the last value is `false`.
fn random_query(rows: &[Row], random: &mut Random) -> (String, Vec<Row>, bool) {
    let mut sql = String::new();
    let mut rows = rows.to_vec();
    if random.below(3) > 0 {
        let filter = random_expr(Type::Boolean, 1 + random.below(3) as u32, random, &column);
        sql += &format!(" WHERE {}", filter.sql);
        rows.retain(|row| truth(&(filter.value)(row)) == Some(true));
    }

    // From here on, expressions are about the groups if there are any.
    let has_groups = random.below(2) == 0;
    let mut items = Vec::new();
    if has_groups {
        let keys: Vec<(Type, Expr)> = (0..random.below(3))
            .map(|_| {
                let kind = TYPES[random.below(3) as usize];
                // A number by itself would be the place of a result.
                let key = random_expr(kind, random.below(2) as u32, random, &column);
                let value = key.value;
                (
                    kind,
                    Expr {
                        sql: format!("COALESCE({}, NULL)", key.sql),
                        value,
                    },
                )
            })
            .collect();
        let aggregates: Vec<_> = (0..=random.below(3))
            .map(|_| random_aggregate(random))
            .collect();
        if !keys.is_empty() {
            let keys: Vec<_> = keys.iter().map(|(_, key)| &key.sql[..]).collect();
            sql += &format!(" GROUP BY {}", keys.join(", "));
        }
        let mut groups: Vec<(Row, Vec<&Row>)> = Vec::new();
        if keys.is_empty() {
            groups.push((Vec::new(), Vec::new()));
        }
        for row in &rows {
            let key: Row = keys.iter().map(|(_, key)| (key.value)(row)).collect();
            match groups.iter_mut().find(|(other, _)| *other == key) {
                Some((_, rows)) => rows.push(row),
                None => groups.push((key, vec![row])),
            }
        }
        let summarized = groups.into_iter().map(|(mut row, rows)| {
            row.extend(aggregates.iter().map(|(_, _, value)| value(&rows)));
            row
        });
        let mut summarized: Vec<Row> = summarized.collect();

        let keys = keys.iter().map(|(kind, key)| (*kind, key.sql.clone()));
        let aggregates = aggregates.iter().map(|(kind, sql, _)| (*kind, sql.clone()));
        let columns: Vec<_> = keys.chain(aggregates).collect();
        let leaf = |kind: Type, random: &mut Random| {
            let places = (0..columns.len()).filter(|&place| columns[place].0 == kind);
            let places: Vec<_> = places.collect();
            if places.is_empty() {
                let value = literal(kind, random);
                return expr(quoted(&value), move |_| value.clone());
            }
            let place = places[random.below(places.len() as u64) as usize];
            expr(columns[place].1.clone(), move |row| row[place].clone())
        };
        if random.below(3) == 0 {
            let filter = random_expr(Type::Boolean, 2, random, &leaf);
            sql += &format!(" HAVING {}", filter.sql);
            summarized.retain(|row| truth(&(filter.value)(row)) == Some(true));
        }
        for _ in 0..=random.below(3) {
            let kind = TYPES[random.below(3) as usize];
            items.push(random_expr(kind, random.below(3) as u32, random, &leaf));
        }
        // Otherwise there could be no aggregate at all.
        items.push(expr(columns[columns.len() - 1].1.clone(), {
            let last = columns.len() - 1;
            move |row| row[last].clone()
        }));
        rows = summarized;
    } else {
        for _ in 0..=random.below(3) {
            let kind = TYPES[random.below(3) as usize];
            items.push(random_expr(kind, random.below(3) as u32, random, &column));
        }
    }

    let result = rows
        .iter()
        .map(|row| items.iter().map(|item| (item.value)(row)).collect());
    let mut result: Vec<Row> = result.collect();
    let distinct = random.below(3) == 0;
    if distinct {
        let mut seen: Vec<Row> = Vec::new();
        result.retain(|row| {
            let is_new = !seen.contains(row);
            if is_new {
                seen.push(row.clone());
            }
            is_new
        });
    }
    let list: Vec<_> = items.iter().map(|item| &item.sql[..]).collect();
    let start = if distinct {
        "SELECT DISTINCT"
    } else {
        "SELECT"
    };
    sql = format!("{start} {} FROM t{sql}", list.join(", "));
    if random.below(3) == 0 {
        result.sort_by(compare_rows);
        return (sql, result, false);
    }

    // With all columns, rows that are the same in the order are the same.
    let mut keys: Vec<(usize, bool)> = (0..items.len())
        .map(|i| (i, random.below(2) == 0))
        .collect();
    random.shuffle(&mut keys);
    let list = keys.iter().map(|(column, descending)| {
        format!("{}{}", column + 1, if *descending { " DESC" } else { "" })
    });
    sql += &format!(" ORDER BY {}", list.collect::<Vec<_>>().join(", "));
    result.sort_by(|a, b| {
        let orders = keys.iter().map(|&(column, descending)| {
            let order = order(&a[column], &b[column]);
            if descending { order.reverse() } else { order }
        });
        orders.fold(Ordering::Equal, Ordering::then)
    });
    if random.below(2) == 0 {
        let (limit, offset) = (random.below(20) as usize, random.below(5) as usize);
        sql += &format!(" LIMIT {limit} OFFSET {offset}");
        result = result.into_iter().skip(offset).take(limit).collect();
    }
    (sql, result, true)
}

/// Replaces numbers and texts in a query by parameters. In `ORDER BY`, numbers
/// stand for columns, so they stay.
fn with_parameters(sql: &str, numbered: bool) -> (String, Vec<Value>) {
    let (mut result, mut values) = (String::new(), Vec::new());
    let (body, order) = sql.split_once(" ORDER BY ").unwrap_or((sql, ""));
    let (order, limit) = order.split_once(" LIMIT ").unwrap_or((order, ""));
    let mut replace = |part: &str| {
        let mut rest = part;
        while let Some(c) = rest.chars().next() {
            let is_text = c == '\'';
            let length = match c {
                '\'' => 2 + rest[1..].find('\'').unwrap(),
                '0'..='9' => rest.bytes().take_while(u8::is_ascii_digit).count(),
                _ => {
                    result.push(c);
                    rest = &rest[c.len_utf8()..];
                    continue;
                }
            };
            let (token, after) = rest.split_at(length);
            rest = after;
            let value = match is_text {
                true => Value::Text(token.trim_matches('\'').into()),
                false => Value::Integer(token.parse().unwrap()),
            };
            let place = values.iter().position(|other| numbered && *other == value);
            let place = place.unwrap_or_else(|| {
                values.push(value);
                values.len() - 1
            });
            result.push('?');
            if numbered {
                result += &(place + 1).to_string();
            }
        }
    };
    replace(body);
    if !order.is_empty() {
        replace(" ORDER BY ");
        let marked = order.replace(|c: char| c.is_ascii_digit(), "#");
        replace(&marked);
    }
    if !limit.is_empty() {
        replace(" LIMIT ");
        replace(limit);
    }
    for digit in order.chars().filter(char::is_ascii_digit) {
        result = result.replacen('#', &digit.to_string(), 1);
    }
    (result, values)
}

fn compare_rows(a: &Row, b: &Row) -> Ordering {
    let orders = a.iter().zip(b).map(|(a, b)| order(a, b));
    orders.fold(Ordering::Equal, Ordering::then)
}

#[test]
fn queries_agree_with_a_simple_model() {
    let (mut found, mut with_files, mut empty, mut parameters) = (0, 0, 0, 0);
    for seed in 0..150 {
        let mut random = Random::new(seed);
        let disk = SimDisk::new();
        let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, c BOOLEAN)")
            .unwrap();
        for index in ["(a, b)", "(b)", "(c, a, id)"] {
            if random.below(2) == 0 {
                let name = index.len();
                db.execute(&format!("CREATE INDEX i{name} ON t {index}"))
                    .unwrap();
            }
        }
        let mut rows: Vec<Row> = Vec::new();
        for part in 0..3 {
            if part == 1 {
                // From here on, the changes are only in memory.
                db.execute("BEGIN").unwrap();
            }
            for _ in 0..random.below(40) {
                let id = rows.len() as i64;
                let kinds = [Type::Integer, Type::Text, Type::Boolean];
                let mut row = vec![Value::Integer(id)];
                row.extend(kinds.map(|kind| literal(kind, &mut random)));
                let values: Vec<_> = row.iter().map(quoted).collect();
                db.execute(&format!("INSERT INTO t VALUES ({})", values.join(", ")))
                    .unwrap();
                rows.push(row);
            }
            if !rows.is_empty() {
                let place = random.below(rows.len() as u64) as usize;
                let value = literal(Type::Text, &mut random);
                db.execute(&format!(
                    "UPDATE t SET b = {} WHERE id = {place}",
                    quoted(&value)
                ))
                .unwrap();
                rows[place][2] = value;
            }
            for _ in 0..40 {
                db.pager
                    .set_memory([1, 1000, 1 << 24][random.below(3) as usize]);
                let (sql, expected, is_sorted) = random_query(&rows, &mut random);
                let before = disk.temporary_blocks();
                let (with_parameters, values) = with_parameters(&sql, random.below(2) == 0);
                parameters += values.len();
                let other = db.execute_with(&with_parameters, &values);
                let mut result = match (db.execute(&sql), other) {
                    (
                        Ok(QueryResult::Rows { rows, .. }),
                        Ok(QueryResult::Rows { rows: other, .. }),
                    ) => {
                        assert!(rows == other, "seed {seed}: {with_parameters} {values:?}");
                        rows
                    }
                    other => panic!("seed {seed}: {sql}: {other:?}"),
                };
                if !is_sorted {
                    result.sort_by(compare_rows);
                }
                assert!(
                    result == expected,
                    "seed {seed}: {sql}\n{result:?}\n{expected:?}"
                );
                found += result.len();
                empty += u32::from(result.is_empty());
                assert!(disk.sessions_with_temporary_files().is_empty(), "{sql}");
                with_files += u32::from(disk.temporary_blocks() > before);
            }
        }
    }
    assert!(
        found > 120_000 && with_files > 5000 && empty < 6000 && parameters > 50_000,
        "{found}, {with_files}, {empty}, {parameters}"
    );
}
