//! Decides in which order to join the tables of a query, and when to check which
//! part of its conditions.
//!
//! Conditions are split into the terms that are joined by `AND`. Each is checked
//! as soon as all the tables that it is about are there, so that few rows are
//! joined. Only terms that can fail, such as a division, aren't checked before
//! those that the statement has before them, because these may be there to avoid
//! that.

use std::ops::Range;
use std::sync::Arc;

use crate::catalog::{Catalog, Index, Table};
use crate::changes;
use crate::error::Result;
use crate::expr;
use crate::join::{Join, Right, Spread};
use crate::query::{Filter, Read, Source, Step};
use crate::scope::Scope;
use crate::sql::ast::{CompareOp, Expr, Function, JoinCondition, Joined};
use crate::value::DataType;

/// A table of a query, and how it is joined with the ones before it.
pub struct Part {
    pub table: Arc<Table>,
    /// Is about the columns of all tables up to this one.
    condition: Option<Expr<usize>>,
    /// Whether rows stay that have no partner in this table.
    keep: bool,
    /// The places of its columns.
    columns: Range<usize>,
}

/// Finds the tables in `FROM`, and the columns that their conditions are about.
pub fn bind(catalog: &Catalog, tables: Vec<Joined>) -> Result<(Scope, Vec<Part>)> {
    let mut scope = Scope::default();
    let mut parts = Vec::with_capacity(tables.len());
    for joined in tables {
        let table = catalog.table(&joined.table)?.clone();
        let start = scope.width();
        scope.add(&table, &joined.name)?;
        let condition = match joined.condition {
            JoinCondition::None => None,
            JoinCondition::On(condition) => Some(expr::bind_as(
                condition,
                DataType::Boolean,
                "ON",
                &|name| scope.resolve(name),
            )?),
            JoinCondition::Using(names) => {
                let mut terms = Vec::with_capacity(names.len());
                for (left, right) in scope.join_using(&names)? {
                    expr::check_comparable(scope.data_type(left), scope.data_type(right))?;
                    let [left, right] = [left, right].map(|place| Box::new(Expr::Column(place)));
                    terms.push(Expr::Compare(CompareOp::Eq, left, right));
                }
                Some(Expr::And(terms))
            }
        };
        parts.push(Part {
            table,
            condition,
            keep: joined.keep,
            columns: start..scope.width(),
        });
    }
    Ok((scope, parts))
}

/// Tables of a query, with one bit for each. There are at most 64.
type Tables = u64;

/// One of the conditions that all have to be true.
struct Term {
    expr: Expr<usize>,
    tables: Tables,
}

/// When to check the terms: on the rows of each table by itself, while it is
/// joined, and after that.
#[derive(Default, Clone)]
struct Checks {
    alone: Vec<Expr<usize>>,
    joining: Vec<Expr<usize>>,
    after: Vec<Expr<usize>>,
}

/// Joins at least one table, and keeps the rows that meet the condition. They
/// have the columns of all tables, in the order of the statement.
pub fn join(
    source: &mut Source,
    mut parts: Vec<Part>,
    filter: Option<Expr<usize>>,
    types: &[DataType],
) -> Result<Box<dyn Step>> {
    let mut terms = Vec::new();
    let mut checks = vec![Checks::default(); parts.len()];
    for place in 0..parts.len() {
        let condition = parts[place].condition.take();
        match (parts[place].keep, condition) {
            (_, None) => {}
            (false, Some(condition)) => split(condition, &parts, &mut terms),
            (true, Some(condition)) => {
                let mut own = Vec::new();
                split(condition, &parts, &mut own);
                let Checks { alone, joining, .. } = &mut checks[place];
                for term in own {
                    let is_alone = term.tables | 1 << place == 1 << place;
                    match is_alone && (joining.is_empty() || !can_fail(&term.expr)) {
                        true => alone.push(term.expr),
                        false => joining.push(term.expr),
                    }
                }
            }
        }
    }
    if let Some(filter) = filter {
        split(filter, &parts, &mut terms);
    }

    let order = find_order(source, &parts, &terms, &checks)?;
    // Where a term is that the statement has before a later one.
    let mut latest = 0;
    for Term { expr, tables } in terms {
        let places = (0..order.len()).filter(|&place| tables >> order[place] & 1 == 1);
        let mut place = places.max().unwrap_or(0);
        let can_fail = can_fail(&expr);
        if can_fail {
            place = place.max(latest);
        }
        latest = latest.max(place);
        let table = order[place];
        let checks = &mut checks[table];
        if parts[table].keep {
            checks.after.push(expr);
        } else if place == 0 || tables == 1 << table && (checks.joining.is_empty() || !can_fail) {
            checks.alone.push(expr);
        } else {
            checks.joining.push(expr);
        }
    }

    let width = types.len();
    let mut joined: Option<Box<dyn Step>> = None;
    for &place in &order {
        let Checks {
            alone,
            joining,
            after,
        } = std::mem::take(&mut checks[place]);
        let Part {
            table,
            keep,
            columns,
            ..
        } = &parts[place];
        let start = columns.start;
        let alone = shift(alone, start)?;
        let step: Box<dyn Step> = match joined.take() {
            None => {
                let read = Read::new(table, all(alone));
                Box::new(Spread { read, start, width })
            }
            Some(left) => {
                let right = Right::new(table.clone(), alone, start);
                Box::new(Join::new(left, right, joining, *keep, types)?)
            }
        };
        joined = Some(match all(after) {
            None => step,
            Some(filter) => Box::new(Filter {
                input: step,
                filter,
                what: "rows that meet the condition",
            }),
        });
    }
    Ok(joined.expect("there is a table"))
}

/// Joins terms with `AND`.
pub fn all(mut terms: Vec<Expr<usize>>) -> Option<Expr<usize>> {
    match terms.len() {
        0 => None,
        1 => terms.pop(),
        _ => Some(Expr::And(terms)),
    }
}

/// Makes terms about one table use the columns of its rows, of which the first
/// is at `start` in the joined ones.
fn shift(terms: Vec<Expr<usize>>, start: usize) -> Result<Vec<Expr<usize>>> {
    fn shift(expr: Expr<usize>, start: usize) -> Result<Expr<usize>> {
        expr.map_children(&mut |column| Ok(column - start), &mut |child| {
            shift(child, start)
        })
    }
    terms.into_iter().map(|term| shift(term, start)).collect()
}

/// Adds the terms of a condition.
fn split(condition: Expr<usize>, parts: &[Part], terms: &mut Vec<Term>) {
    match condition {
        Expr::And(list) => list.into_iter().for_each(|term| split(term, parts, terms)),
        expr => {
            let tables = tables_of(&expr, parts);
            terms.push(Term { expr, tables });
        }
    }
}

/// The tables that an expression is about.
fn tables_of(expr: &Expr<usize>, parts: &[Part]) -> Tables {
    let mut tables = match expr {
        Expr::Column(column) => 1 << parts.partition_point(|part| part.columns.end <= *column),
        _ => 0,
    };
    expr.for_each_child(&mut |child| tables |= tables_of(child, parts));
    tables
}

/// Whether there can be an error when an expression is evaluated.
pub fn can_fail(expr: &Expr<usize>) -> bool {
    let mut can_fail = match expr {
        Expr::Calculate(..) | Expr::Negate(_) => true,
        Expr::Call(function, _) => matches!(function, Function::Abs | Function::Substr),
        Expr::Like { escape, .. } => escape.is_some(),
        _ => false,
    };
    expr.for_each_child(&mut |child| can_fail = can_fail || self::can_fail(child));
    can_fail
}

/// How many different values to expect in a column that isn't unique.
const DIFFERENT: f64 = 200.0;

/// What is known about the rows of a table. All of it is a guess, because there
/// are no statistics.
struct Estimate {
    /// How many there are.
    all: f64,
    /// How many meet the conditions that are only about this table.
    found: f64,
}

/// Picks the order in which to join the tables: first the one of which the
/// fewest rows are needed, then always the one that leads to the fewest rows.
/// Tables for which that is the same stay in their order. `LEFT JOIN`s keep
/// their places, and tables aren't moved past them.
fn find_order(
    source: &mut Source,
    parts: &[Part],
    terms: &[Term],
    checks: &[Checks],
) -> Result<Vec<usize>> {
    if let [_] = parts {
        return Ok(vec![0]);
    }
    let mut tables = Vec::with_capacity(parts.len());
    for (place, part) in parts.iter().enumerate() {
        let all = changes::estimate_rows(source, part.table.id)?.max(1) as f64;
        let own = terms.iter().filter(|term| term.tables == 1 << place);
        let own = own.filter(|_| !part.keep).map(|term| &term.expr);
        let own = own.chain(&checks[place].alone);
        let found = (all * share(part, all, own)).max(1.0);
        tables.push(Estimate { all, found });
    }
    let mut order = Vec::with_capacity(parts.len());
    let mut done = 0;
    for run in parts.chunk_by(|_, next| !next.keep) {
        let first = order.len();
        let mut left: Vec<usize> = (first..first + run.len()).collect();
        // Only a run after the first one begins with a LEFT JOIN.
        let mut is_fixed = run[0].keep;
        while !left.is_empty() {
            let mut best: Option<(usize, bool, f64)> = None;
            for (at, &place) in left.iter().enumerate() {
                let (is_joined, rows) = add(parts, &tables, terms, done, place);
                let found = (at, is_joined || rows <= 1.0, rows);
                if best.is_none_or(|best| (!found.1, found.2) < (!best.1, best.2)) {
                    best = Some(found);
                }
                if is_fixed {
                    break;
                }
            }
            let (at, ..) = best.expect("there are tables left");
            let place = left.remove(at);
            is_fixed = false;
            done |= 1 << place;
            order.push(place);
        }
    }
    Ok(order)
}

/// Whether a table has something to do with those that are done, and how many of
/// its rows to expect for each of the rows so far.
fn add(
    parts: &[Part],
    tables: &[Estimate],
    terms: &[Term],
    done: Tables,
    place: usize,
) -> (bool, f64) {
    let bit = 1 << place;
    let (mut is_joined, mut share, mut columns) = (false, 1.0, Vec::new());
    for Term { expr, tables: used } in terms {
        if done == 0 || used & bit == 0 || used & !(done | bit) != 0 || used & done == 0 {
            continue;
        }
        let Expr::Compare(CompareOp::Eq, left, right) = expr else {
            share /= 3.0;
            continue;
        };
        is_joined = true;
        let mut different: f64 = 1.0;
        for side in [left, right] {
            if let Expr::Column(column) = **side {
                let owner = parts.partition_point(|part| part.columns.end <= column);
                let column = column - parts[owner].columns.start;
                if owner == place {
                    columns.push(column);
                }
                let all = tables[owner].all;
                different = different.max(match is_unique(&parts[owner].table, &[column]) {
                    true => all,
                    false => all.min(DIFFERENT),
                });
            }
        }
        share /= different;
    }
    let Estimate { all, found } = tables[place];
    if is_unique(&parts[place].table, &columns) {
        share = f64::min(share, 1.0 / all);
    }
    (is_joined, found * share)
}

/// Whether there can be only one row with certain values in these columns.
fn is_unique(table: &Table, columns: &[usize]) -> bool {
    let covers = |index: &Index| index.columns.iter().all(|column| columns.contains(column));
    let mut indexes = table.indexes.iter();
    indexes.any(|index| index.unique && index.is_usable() && covers(index))
}

/// Which share of a table's rows may meet all of these terms.
fn share<'e>(part: &Part, all: f64, terms: impl Iterator<Item = &'e Expr<usize>>) -> f64 {
    let different = all.min(DIFFERENT);
    let (mut share, mut count, mut columns) = (1.0, 1.0, Vec::new());
    for term in terms {
        share *= match term {
            Expr::Compare(CompareOp::Eq, left, right) => {
                for side in [left, right] {
                    if let Expr::Column(column) = **side {
                        columns.push(column - part.columns.start);
                    }
                }
                1.0 / different
            }
            Expr::In {
                operand,
                list,
                negated: false,
            } => {
                if let Expr::Column(column) = **operand {
                    columns.push(column - part.columns.start);
                    count *= list.len() as f64;
                }
                (list.len() as f64 / different).min(1.0)
            }
            Expr::IsNull { negated: false, .. } => 0.1,
            Expr::Between { negated: false, .. } => 0.1,
            _ => 1.0 / 3.0,
        };
    }
    match is_unique(&part.table, &columns) {
        true => share.min(count / all),
        false => share,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::Row;
    use crate::sql::{self, ast::Command, ast::Statement};
    use crate::testing::Random;
    use crate::testing::sim_disk::SimDisk;
    use crate::value::Value;
    use crate::{Database, QueryResult};

    fn run(db: &mut Database, sql: &str) -> Result<Vec<Row>> {
        db.execute(sql).map(|result| match result {
            QueryResult::Rows { rows, .. } => rows,
            _ => Vec::new(),
        })
    }

    /// Joins the tables of a query in the order of the statement, and checks each
    /// condition where it is.
    fn join_slowly(db: &mut Database, sql: &str) -> Result<Vec<Row>> {
        let (command, _) = sql::parse(sql)?;
        let Command::Statement(Statement::Select(select)) = command else {
            panic!("{sql}");
        };
        let (scope, parts) = bind(&db.catalog, select.tables)?;
        let filter = select.filter.map(|filter| {
            let resolve = |name: &_| scope.resolve(name);
            expr::bind(filter, &resolve).unwrap().0
        });
        let mut rows = vec![Row::new()];
        for part in parts {
            let others = run(db, &format!("SELECT * FROM {}", part.table.name))?;
            let mut joined = Vec::new();
            for row in rows {
                let before = joined.len();
                for other in &others {
                    let both = [&row[..], other].concat();
                    let fits = part.condition.as_ref().map(|c| expr::truth(c, &both));
                    if fits.transpose()?.unwrap_or(Some(true)) == Some(true) {
                        joined.push(both);
                    }
                }
                if part.keep && joined.len() == before {
                    joined.push([row, vec![Value::Null; part.columns.len()]].concat());
                }
            }
            rows = joined;
        }
        if let Some(filter) = filter {
            let mut kept = Vec::new();
            for row in rows {
                if expr::truth(&filter, &row)? == Some(true) {
                    kept.push(row);
                }
            }
            rows = kept;
        }
        Ok(rows)
    }

    /// A random condition about the first tables of a query.
    fn condition(random: &mut Random, tables: u64) -> String {
        let mut terms = Vec::new();
        for _ in 0..=random.below(3) {
            let [a, c] = [(); 2].map(|()| {
                let name = ["id", "a", "b"][random.below(3) as usize];
                format!("x{}.{name}", random.below(tables))
            });
            let (b, number) = (format!("x{}.a", tables - 1), random.below(8));
            terms.push(match random.below(12) {
                0..4 => format!("{b} = {a}"),
                4 => format!("{a} = {c}"),
                5 => format!("{a} < {c}"),
                6 => format!("{a} = {number}"),
                7 => format!("({a} = {b} OR {c} > {number})"),
                8 => format!("{a} + 1 = {c}"),
                9 => format!("{c} IS NULL"),
                10 => format!("12 / {a} > {c}"),
                _ => format!("{c} IN ({number}, {a})"),
            });
        }
        terms.join(" AND ")
    }

    #[test]
    fn joins_give_the_right_rows() {
        let (mut compared, mut rows, mut failed, mut divided) = (0, 0, 0, 0);
        for seed in 0..60 {
            let mut random = Random::new(seed);
            let disk = SimDisk::new();
            let mut db = Database::open_on(Box::new(disk.clone())).unwrap();
            for table in 0..3 {
                let key = ["", " PRIMARY KEY"][random.below(2) as usize];
                let sql = format!("CREATE TABLE t{table} (id INTEGER{key}, a INTEGER, b INTEGER)");
                db.execute(&sql).unwrap();
                for (number, columns) in ["a", "a, b", "b"].iter().enumerate() {
                    if random.below(3) == 0 {
                        let sql = format!("CREATE INDEX i{table}{number} ON t{table} ({columns})");
                        db.execute(&sql).unwrap();
                    }
                }
            }
            // Some of the rows are only in the transaction.
            for is_own in [false, true] {
                if is_own {
                    db.execute("BEGIN").unwrap();
                }
                for table in 0..3 {
                    let most = [6, 30][random.below(2) as usize];
                    for id in 0..=random.below(most) {
                        let id = id + if is_own { 100 } else { 0 };
                        let mut value = || match random.below(9) {
                            8 => "NULL".into(),
                            value => value.to_string(),
                        };
                        let (a, b) = (value(), value());
                        db.execute(&format!("INSERT INTO t{table} VALUES ({id}, {a}, {b})"))
                            .unwrap();
                    }
                }
            }
            db.execute("UPDATE t1 SET a = 3 WHERE b = 2").unwrap();
            db.execute("DELETE FROM t2 WHERE b = 1").unwrap();
            for _ in 0..40 {
                let count = 2 + random.below(2);
                let mut sql = format!("SELECT * FROM t{} x0", random.below(3));
                for number in 1..count {
                    let name = format!("t{} x{number}", random.below(3));
                    let condition = condition(&mut random, number + 1);
                    sql += &match random.below(6) {
                        0 if number == 1 => format!(", {name}"),
                        0..4 => format!(" JOIN {name} ON {condition}"),
                        _ => format!(" LEFT JOIN {name} ON {condition}"),
                    };
                }
                if random.below(2) == 0 {
                    sql += &format!(" WHERE {}", condition(&mut random, count));
                }
                let Ok(mut expected) = join_slowly(&mut db, &sql) else {
                    failed += 1;
                    continue;
                };
                let memory = [0, 300, 2000, 1 << 20][random.below(4) as usize];
                db.pager.set_memory(memory);
                let before = disk.temporary_blocks();
                let mut found = run(&mut db, &sql).unwrap_or_else(|e| panic!("{seed}, {sql}: {e}"));
                divided += u32::from(disk.temporary_blocks() > before);
                let sort = |rows: &mut Vec<Row>| rows.sort_by_key(|row| format!("{row:?}"));
                sort(&mut expected);
                sort(&mut found);
                assert!(
                    found == expected,
                    "{seed}, {memory}, {sql}:\n{found:?}\n{expected:?}"
                );
                compared += 1;
                rows += found.len();
            }
        }
        assert!(compared > 1500 && rows > 20_000 && failed > 50 && divided > 200);
    }

    /// Looking up rows has to end if it takes too long, whatever the reason is.
    #[test]
    fn looking_up_rows_ends_in_time() {
        let mut db = Database::open_on(Box::new(SimDisk::new())).unwrap();
        db.execute_script(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER);
             CREATE TABLE u (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER);
             CREATE INDEX i ON u (a, b)",
        )
        .unwrap();
        for table in ["t", "u"] {
            let rows: Vec<_> = (0..5000).map(|i| format!("({i}, {i}, 1)")).collect();
            let sql = format!("INSERT INTO {table} VALUES {}", rows.join(", "));
            db.execute(&sql).unwrap();
        }
        let list: Vec<_> = (0..45).map(|i| i.to_string()).collect();
        let many = format!("u.b IN ({})", list.join(", "));
        db.execute("BEGIN").unwrap();
        // Each row, page and block is a step.
        for (condition, count, steps) in [
            ("u.a = t.a", 5000, 40_000),
            (&format!("u.a = t.a AND {many}"), 5000, 40_000),
            ("u.a = t.a AND u.b = 1", 1000, 40_000),
        ] {
            if count == 1000 {
                db.execute("DELETE FROM u WHERE id >= 1000").unwrap();
            }
            db.interrupter().interrupt_after(steps);
            let sql = format!("SELECT COUNT(u.id) FROM t LEFT JOIN u ON {condition}");
            let found = run(&mut db, &sql);
            db.interrupter().interrupt_after(0);
            let found = found.unwrap_or_else(|e| panic!("{condition}: {e}"));
            assert_eq!(found, [[Value::Integer(count)]], "{condition}");
        }
    }
}
