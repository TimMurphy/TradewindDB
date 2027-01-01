//! Decides which index to use to find the rows that meet a condition.
//!
//! An index helps if terms of the condition that are joined by `AND` compare its
//! first columns with constants: any number of them with `=`, and the one after
//! those with `<`, `<=`, `>` or `>=`. The entries to look at are then next to
//! each other. They lead to all the rows that can meet the condition, and maybe
//! to others, so the whole condition still has to be checked.

use crate::catalog::{Index, Table};
use crate::expr;
use crate::sql::ast::{CompareOp, Expr};
use crate::storage::entry;
use crate::value::Value;

/// A part of an index that has the entries of all rows of interest.
#[derive(Debug, PartialEq, Eq)]
pub struct Lookup {
    pub index: Index,
    /// No key of these entries is less.
    pub start: Vec<u8>,
    /// All of them are less than this, if there is a limit.
    pub end: Option<Vec<u8>>,
    /// Whether only one row can have the values, whose key is then `start`.
    pub single: bool,
}

impl Lookup {
    /// Whether an entry with this key is in the part.
    pub fn contains(&self, key: &[u8]) -> bool {
        key >= &self.start[..] && self.end.as_ref().is_none_or(|end| key < &end[..])
    }
}

/// A term of the condition: a column, and what it is compared with. That is
/// never `NULL`, and so neither is the column in any row that meets it.
type Term = (usize, CompareOp, Value);

/// Picks the best index for a condition, if any fits. First come unique ones of
/// which all columns have to have certain values. Then it is the number of
/// columns with such values that counts, and then whether the next one has a
/// range.
pub fn find(table: &Table, condition: &Expr<usize>) -> Option<Lookup> {
    let mut terms = Vec::new();
    collect_terms(condition, &mut terms);
    let mut best = None;
    for index in &table.indexes {
        // Rows are missing in those that are still being built.
        if !index.is_usable() {
            continue;
        }
        let equal: Vec<_> = index
            .columns
            .iter()
            .map_while(|&column| {
                let mut terms = terms.iter();
                let term = terms.find(|(c, op, _)| *c == column && *op == CompareOp::Eq);
                term.map(|(_, _, value)| value.clone())
            })
            .collect();
        let single = index.unique && equal.len() == index.columns.len();
        let ranges: Vec<_> = match index.columns.get(equal.len()) {
            Some(column) => terms.iter().filter(|term| term.0 == *column).collect(),
            None => Vec::new(),
        };
        let ranges = ranges.iter().filter(|term| term.1 != CompareOp::NotEq);
        let ranges: Vec<_> = ranges.copied().collect();
        let rank = (single, equal.len(), !ranges.is_empty());
        if rank > best.as_ref().map_or((false, 0, false), |(rank, _)| *rank) {
            best = Some((rank, (index, equal, ranges)));
        }
    }
    let ((single, ..), (index, equal, ranges)) = best?;
    let (start, end) = bounds(&entry::encode(&equal), &ranges);
    Some(Lookup {
        index: index.clone(),
        start,
        end,
        single,
    })
}

/// Finds the comparisons of a column with a constant that have to be true for
/// the condition to be.
fn collect_terms(condition: &Expr<usize>, terms: &mut Vec<Term>) {
    match condition {
        Expr::And(parts) => parts.iter().for_each(|part| collect_terms(part, terms)),
        Expr::Compare(op, left, right) => {
            let (column, op, value) = match (&**left, &**right) {
                (Expr::Column(column), value) => (*column, *op, value),
                (value, Expr::Column(column)) => (*column, turned_around(*op), value),
                _ => return,
            };
            if let Some(value) = constant(value) {
                terms.push((column, op, value));
            }
        }
        Expr::Between {
            operand,
            low,
            high,
            negated: false,
        } => {
            if let Expr::Column(column) = **operand {
                let low = constant(low).map(|value| (column, CompareOp::GreaterEq, value));
                let high = constant(high).map(|value| (column, CompareOp::LessEq, value));
                terms.extend(low.into_iter().chain(high));
            }
        }
        _ => {}
    }
}

/// The operator for when the operands are exchanged.
fn turned_around(op: CompareOp) -> CompareOp {
    match op {
        CompareOp::Less => CompareOp::Greater,
        CompareOp::LessEq => CompareOp::GreaterEq,
        CompareOp::Greater => CompareOp::Less,
        CompareOp::GreaterEq => CompareOp::LessEq,
        CompareOp::Eq | CompareOp::NotEq => op,
    }
}

/// The value of an expression without columns, if it has one that isn't `NULL`.
fn constant(expr: &Expr<usize>) -> Option<Value> {
    if !expr::is_constant(expr) {
        return None;
    }
    // If it has none, that is an error when it is evaluated for a row.
    let value = expr::evaluate(expr, &[]).ok()?;
    (value != Value::Null).then_some(value)
}

/// Where the entries start and end that have `prefix`, and whose next column
/// meets all of these comparisons.
fn bounds(prefix: &[u8], ranges: &[&Term]) -> (Vec<u8>, Option<Vec<u8>>) {
    let mut start = prefix.to_vec();
    let mut end = entry::after(prefix);
    if !ranges.is_empty() {
        // No comparison with NULL is true.
        let null = [prefix, &entry::encode(&[Value::Null])].concat();
        start = entry::after(&null).unwrap_or(null);
    }
    for (_, op, value) in ranges {
        let key = [prefix, &entry::encode(std::slice::from_ref(value))].concat();
        // Keys go on after the value, so those with it are between these two.
        let after = entry::after(&key);
        match op {
            CompareOp::Less => end = least(end, Some(key)),
            CompareOp::LessEq => end = least(end, after),
            CompareOp::Greater => start = start.max(after.unwrap_or(key)),
            CompareOp::GreaterEq => start = start.max(key),
            CompareOp::Eq | CompareOp::NotEq => {}
        }
    }
    (start, end)
}

/// The lower of two limits, where `None` is no limit.
fn least(a: Option<Vec<u8>>, b: Option<Vec<u8>>) -> Option<Vec<u8>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Build;
    use crate::changes::TableId;
    use crate::sql::ast::{Column, Command, Select, Statement};
    use crate::sql::parse;
    use crate::value::DataType;

    /// A table with the integers `a` to `d`, and an index for each list of
    /// columns, whose root page is its place in the list.
    fn table(indexes: &[(bool, &[usize])]) -> Table {
        let columns = ["a", "b", "c", "d"].map(|name| Column {
            name: name.into(),
            data_type: DataType::Integer,
            not_null: false,
        });
        let indexes = indexes.iter().enumerate();
        let indexes =
            indexes.map(|(i, (unique, columns))| Index::sample(i as u32, columns, *unique));
        Table {
            name: "t".into(),
            id: TableId::New(0),
            columns: columns.to_vec(),
            indexes: indexes.collect(),
        }
    }

    fn condition(table: &Table, sql: &str) -> Expr<usize> {
        let sql = format!("SELECT * FROM t WHERE {sql}");
        let Ok(Command::Statement(Statement::Select(Select { filter, .. }))) = parse(&sql) else {
            unreachable!()
        };
        expr::bind(filter.unwrap(), &|name| table.resolve(name))
            .unwrap()
            .0
    }

    #[test]
    fn the_best_index_is_chosen() {
        let mut table = table(&[
            (false, &[0]),
            (false, &[1, 0, 2]),
            (true, &[3]),
            (true, &[1, 2]),
        ]);
        for (sql, expected) in [
            ("a = 1", Some(0)),
            ("1 = a AND c = 1", Some(0)),
            ("b = 1 AND a = 1", Some(1)),
            ("a = 1 AND b > 1", Some(0)),
            // A range after the columns with values is better than none.
            ("a = 1 AND b = 1 AND c > 2", Some(1)),
            ("b = 1 AND c > 1", Some(3)),
            ("b = 1", Some(1)),
            // One that leads to a single row is best.
            ("a = 1 AND b = 1 AND d = 1", Some(2)),
            ("(a = 1 AND b = 1) AND c = 1", Some(3)),
            ("d > 1", Some(2)),
            ("d > 1 AND a = - -1", Some(0)),
            // None of these help.
            ("c = 1", None),
            ("a = 1 OR b = 1", None),
            ("NOT a = 1", None),
            ("a <> 1", None),
            ("a IS NULL", None),
            ("a = NULL", None),
            ("a = b", None),
            ("1 = 1", None),
            ("a = -(-9223372036854775808)", None),
            ("a + 0 = 1", None),
            ("a = 1 / 0", None),
            ("a NOT BETWEEN 1 AND 2", None),
            ("a = 2 * 3 - LENGTH('abc')", Some(0)),
            ("d BETWEEN 1 AND 2", Some(2)),
            ("d BETWEEN a AND 2", Some(2)),
        ] {
            let found = find(&table, &condition(&table, sql));
            let found = found.map(|lookup| lookup.index.root);
            assert_eq!(found, expected, "{sql}");
        }
        // One that is being built lacks rows.
        table.indexes[2].build = Build::To(5);
        assert_eq!(find(&table, &condition(&table, "d = 1")), None);
    }

    /// Entries are in the range exactly if their rows meet the condition.
    #[test]
    fn ranges_are_exact() {
        let table = table(&[(false, &[0, 1, 2])]);
        let index = &table.indexes[0];
        let values = [None, Some(-1), Some(0), Some(1), Some(255), Some(i64::MAX)];
        let value = |v: Option<i64>| v.map_or(Value::Null, Value::Integer);
        let mut count = 0;
        for sql in [
            "a = 0",
            "a < 0",
            "a <= 0",
            "a > 0",
            "a >= 0",
            "0 > a",
            "0 <= a",
            "a > -1 AND a < 255",
            "a >= -1 AND a > 0 AND a <= 255 AND a < 9",
            "a > 1 AND a < 0",
            "a BETWEEN 0 AND 255",
            "a = 1 AND b BETWEEN 1 AND 0",
            "a > 9223372036854775807",
            "a >= 9223372036854775807",
            "a = 255 AND b = 255",
            "a = 1 AND b < 1",
            "a = 1 AND b >= 255",
            "a = 9223372036854775807 AND b > 0 AND b <= 255",
            "a = 0 AND b = 1 AND c = 255",
            "a = 0 AND b = 1 AND c > 255",
        ] {
            let condition = condition(&table, sql);
            let lookup = find(&table, &condition).unwrap();
            assert!(!lookup.single);
            for a in values {
                for b in values {
                    for c in values {
                        let row = [value(a), value(b), value(c), Value::Null];
                        let (key, _) = index.entry(&row, u64::MAX).unwrap();
                        let inside = lookup.contains(&key);
                        let meets = expr::truth(&condition, &row).unwrap() == Some(true);
                        assert_eq!(inside, meets, "{sql}: {row:?}");
                        count += u32::from(inside);
                    }
                }
            }
        }
        assert!(count > 500, "{count}");
    }
}
