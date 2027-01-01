//! Decides which indexes to use to find the rows that meet a condition, or to
//! read them in some order.
//!
//! An index helps if terms of the condition that are joined by `AND` are about
//! its first columns: any number of them have to have one of certain values,
//! and the one after those can be compared with `<`, `<=`, `>` or `>=`. The
//! entries to look at are then in one or several ranges. They lead to all the
//! rows that can meet the condition, and maybe to others, so the whole condition
//! still has to be checked.
//!
//! For terms that are joined by `OR`, each needs an index that fits, which can
//! be different ones.

use std::cmp::Reverse;

use crate::catalog::{Index, Table};
use crate::expr;
use crate::number;
use crate::runs::SortKey;
use crate::sql::ast::{CompareOp, Expr};
use crate::storage::entry;
use crate::value::{DataType, Value};

/// How many ranges to look at, at most.
const MAX_RANGES: usize = 100_000;

/// The same for combinations of values of several columns. Those of the first
/// ones may already lead to fewer entries than there are combinations.
const MAX_COMBINATIONS: usize = 1000;

/// How many rows are few, for values that lead to one row each.
const FEW: usize = 100;

/// Entries of an index that are next to each other.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range {
    /// No key of these entries is less.
    pub start: Vec<u8>,
    /// All of them are less than this, if there is a limit.
    pub end: Option<Vec<u8>>,
    /// Whether there is one entry at most, whose key is then `start`.
    pub single: bool,
}

impl Range {
    /// Whether an entry with this key is in the range.
    pub fn contains(&self, key: &[u8]) -> bool {
        key >= &self.start[..] && self.end.as_ref().is_none_or(|end| key < &end[..])
    }
}

/// The parts of an index that have the entries of rows of interest.
#[derive(Debug, PartialEq, Eq)]
pub struct Lookup {
    pub index: Index,
    /// In the order of the index, and without overlaps.
    pub ranges: Vec<Range>,
}

impl Lookup {
    /// Whether an entry with this key is in one of the ranges.
    pub fn contains(&self, key: &[u8]) -> bool {
        let after = self.ranges.partition_point(|range| &range.start[..] <= key);
        after > 0 && self.ranges[after - 1].contains(key)
    }

    /// Adds ranges, and merges those that overlap.
    fn add(&mut self, ranges: Vec<Range>) {
        self.ranges.extend(ranges);
        self.ranges.sort_by(|a, b| a.start.cmp(&b.start));
        self.ranges.dedup_by(|next, last| {
            if *next == *last {
                return true;
            }
            let overlap = last.end.as_ref().is_none_or(|end| next.start < *end);
            if overlap {
                last.end = match (last.end.take(), next.end.take()) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
                last.single = false;
            }
            overlap
        });
    }
}

/// A part of an index to be read in its order.
#[derive(Debug, PartialEq, Eq)]
pub struct Ordered {
    pub index: Index,
    pub range: Range,
    /// Whether to begin at the end.
    pub descending: bool,
}

/// What a term of the condition demands of a column.
enum Test {
    /// To have one of these values. Only `IS NULL` has `NULL` here.
    OneOf(Vec<Value>),
    /// To compare like this with a value that isn't `NULL`.
    Compare(CompareOp, Value),
}

/// A column and a test that it has to pass.
type Term = (usize, Test);

/// How good an index is for a condition. First come unique ones of which all
/// columns have to have certain values, if that leads to few rows. Then it is the number of columns with
/// such values that counts, and then whether the next one has a range, and how
/// few ranges there are.
type Rank = (bool, usize, bool, Reverse<usize>);

/// Picks the best indexes for a condition, if any fit. The list is empty if no row
/// can meet the condition.
pub fn find(table: &Table, condition: &Expr<usize>) -> Option<Vec<Lookup>> {
    find_best(table, &[], condition).map(|(_, lookups)| lookups)
}

/// Does that for a part of the condition. `outer` has the terms around it, which
/// have to be true as well.
fn find_best(
    table: &Table,
    outer: &[&Term],
    condition: &Expr<usize>,
) -> Option<(Rank, Vec<Lookup>)> {
    let (mut terms, mut choices) = (Vec::new(), Vec::new());
    collect_terms(table, condition, &mut terms, &mut choices);
    let terms: Vec<&Term> = outer.iter().copied().chain(&terms).collect();
    if let Some(rank) = find_impossible(&terms) {
        return Some((rank, Vec::new()));
    }
    let mut best = find_index(table, &terms);
    for parts in choices {
        let found = find_for_each(table, &terms, parts);
        if let Some(found) = found
            && best.as_ref().is_none_or(|best| found.0 > best.0)
        {
            best = Some(found);
        }
    }
    best
}

/// The best rank, if one of the terms can't be true for any row.
fn find_impossible(terms: &[&Term]) -> Option<Rank> {
    let is_impossible =
        |(_, test): &&Term| matches!(test, Test::OneOf(values) if values.is_empty());
    let mut terms = terms.iter();
    let found = terms.any(is_impossible);
    found.then_some((true, usize::MAX, true, Reverse(0)))
}

/// Finds indexes for terms that are joined by `OR`. The result is as good as the
/// worst of them.
fn find_for_each(
    table: &Table,
    outer: &[&Term],
    parts: &[Expr<usize>],
) -> Option<(Rank, Vec<Lookup>)> {
    let mut all: Vec<Lookup> = Vec::new();
    let mut ranges: Vec<Vec<Range>> = Vec::new();
    let mut worst = (true, usize::MAX, true);
    let mut total = 0;
    for part in parts {
        let ((single, equal, range, Reverse(count)), lookups) = find_best(table, outer, part)?;
        total += count;
        if total > MAX_RANGES {
            return None;
        }
        worst = worst.min((single, equal, range));
        for lookup in lookups {
            let same = all.iter().position(|other| other.index == lookup.index);
            let place = same.unwrap_or_else(|| {
                let index = lookup.index;
                let empty = Vec::new();
                all.push(Lookup {
                    index,
                    ranges: empty,
                });
                ranges.push(Vec::new());
                all.len() - 1
            });
            ranges[place].extend(lookup.ranges);
        }
    }
    for (lookup, ranges) in all.iter_mut().zip(ranges) {
        lookup.add(ranges);
    }
    let count: usize = all.iter().map(|lookup| lookup.ranges.len()).sum();
    let (single, equal, range) = worst;
    // Each of several indexes could lead to most of the table.
    if all.len() > 1 && equal == 0 {
        return None;
    }
    let rank = (single && count <= FEW, equal, range, Reverse(count));
    Some((rank, all))
}

/// Picks the best index for terms that all have to be true.
fn find_index(table: &Table, terms: &[&Term]) -> Option<(Rank, Vec<Lookup>)> {
    let mut best: Option<(Rank, &Index, Vec<&[Value]>, bool)> = None;
    for index in &table.indexes {
        // Rows are missing in those that are still being built.
        if !table.has_entries(index) {
            continue;
        }
        let (mut lists, mut count) = (Vec::new(), 1);
        for &column in &index.columns {
            let Some(values) = values_of(terms, column) else {
                break;
            };
            let most = match lists.len() {
                0 => MAX_RANGES,
                _ => MAX_COMBINATIONS.max(count),
            };
            if count * values.len() > most {
                break;
            }
            count *= values.len();
            lists.push(values);
        }
        // Several rows can have NULL.
        let unique = index.unique && !lists.iter().any(|values| values.contains(&Value::Null));
        let single = unique && lists.len() == index.columns.len();
        let has_range = !comparisons(terms, index, lists.len()).is_empty();
        let rank = (
            single && count <= FEW,
            lists.len(),
            has_range,
            Reverse(count),
        );
        let is_useful = !lists.is_empty() || has_range;
        if is_useful && best.as_ref().is_none_or(|(other, ..)| rank > *other) {
            best = Some((rank, index, lists, single));
        }
    }
    let (rank, index, lists, single) = best?;
    let comparisons = comparisons(terms, index, lists.len());
    let mut prefixes = vec![Vec::new()];
    for values in &lists {
        let values: Vec<_> = values
            .iter()
            .map(|value| entry::encode(std::slice::from_ref(value)))
            .collect();
        let longer = prefixes.iter().flat_map(|prefix: &Vec<u8>| {
            let values = values.iter();
            values.map(move |value| [&prefix[..], value].concat())
        });
        prefixes = longer.collect();
    }
    let ranges = prefixes.iter().map(|prefix| Range {
        single,
        ..range(prefix, &comparisons, false)
    });
    let mut lookup = Lookup {
        index: index.clone(),
        ranges: Vec::new(),
    };
    lookup.add(ranges.collect());
    Some((rank, vec![lookup]))
}

/// The shortest list of values of which a column has to have one.
fn values_of<'t>(terms: &[&'t Term], column: usize) -> Option<&'t [Value]> {
    let lists = terms.iter().filter_map(|term| match term {
        (other, Test::OneOf(values)) if *other == column => Some(&values[..]),
        _ => None,
    });
    lists.min_by_key(|values| values.len())
}

/// What the column of an index at this place, if it has one, has to compare with.
fn comparisons<'t>(terms: &[&'t Term], index: &Index, place: usize) -> Vec<(CompareOp, &'t Value)> {
    let column = index.columns.get(place);
    let terms = terms.iter().filter_map(|term| match term {
        (other, Test::Compare(op, value)) if Some(other) == column => Some((*op, value)),
        _ => None,
    });
    terms.collect()
}

/// Picks an index to read rows in this order that meet the condition, and maybe
/// others. If [`find`] would use indexes, this one has to make use of the same
/// terms, because others may lead to far more rows. With
/// `not_null`, the column that comes first in the order can't be `NULL`.
pub fn in_order(
    table: &Table,
    condition: Option<&Expr<usize>>,
    order_by: &[SortKey],
    not_null: bool,
) -> Option<Ordered> {
    let mut terms = Vec::new();
    let mut other = None;
    if let Some(condition) = condition {
        collect_terms(table, condition, &mut terms, &mut Vec::new());
        if let Some(((single, equal, has_range, _), lookups)) = find_best(table, &[], condition) {
            // There are few rows then.
            let [lookup] = &lookups[..] else {
                return None;
            };
            if single {
                return None;
            }
            other = Some(used_columns(&lookup.index, equal, has_range));
        }
    }
    let terms: Vec<&Term> = terms.iter().collect();
    let value_of = |column: usize| match values_of(&terms, column) {
        Some([value]) => Some(value),
        _ => None,
    };
    let mut best = None;
    for index in &table.indexes {
        if !table.has_entries(index) {
            continue;
        }
        let is_fixed = |column| value_of(column).is_some();
        let Some(descending) = direction(table, index, order_by, &is_fixed) else {
            continue;
        };
        let values = index.columns.iter().map_while(|column| value_of(*column));
        let values: Vec<_> = values.cloned().collect();
        let comparisons = comparisons(&terms, index, values.len());
        let rank = (values.len(), !comparisons.is_empty());
        let used = used_columns(index, rank.0, rank.1);
        if other.as_ref().is_none_or(|other| used == *other)
            && best.as_ref().is_none_or(|(last, _)| rank > *last)
        {
            let first = order_by.first().map(|(column, _)| column);
            let not_null = not_null && index.columns.get(values.len()) == first;
            best = Some((rank, (index, values, comparisons, descending, not_null)));
        }
    }
    let (_, (index, values, comparisons, descending, not_null)) = best?;
    Some(Ordered {
        index: index.clone(),
        range: range(&entry::encode(&values), &comparisons, not_null),
        descending,
    })
}

/// The columns of an index that terms of a condition are about: the first ones,
/// which have certain values, in any order, and maybe one with a range.
fn used_columns(index: &Index, equal: usize, has_range: bool) -> (Vec<usize>, Option<usize>) {
    let mut columns = index.columns[..equal].to_vec();
    columns.sort_unstable();
    (
        columns,
        index.columns.get(equal).copied().filter(|_| has_range),
    )
}

/// Whether the entries of an index are in this order, or in the opposite one,
/// for which this is `true`. `is_fixed` tells whether a column has the same value
/// in all rows.
fn direction(
    table: &Table,
    index: &Index,
    order: &[SortKey],
    is_fixed: &dyn Fn(usize) -> bool,
) -> Option<bool> {
    let mut left = order.iter().filter(|(column, _)| !is_fixed(*column));
    let mut next = left.next();
    let mut direction = None;
    for &column in &index.columns {
        match next {
            None => break,
            Some(&(wanted, descending)) if wanted == column => {
                if *direction.get_or_insert(descending) != descending {
                    return None;
                }
                next = left.next();
            }
            Some(_) if is_fixed(column) => {}
            Some(_) => return None,
        }
    }
    // No two rows are the same in all columns of a unique index, unless one is
    // NULL, so what comes after these makes no difference.
    let mut columns = index.columns.iter();
    let is_complete = index.unique && columns.all(|&column| table.columns[column].not_null);
    (next.is_none() || is_complete).then_some(direction.unwrap_or(false))
}

/// Finds the terms that have to be true for the condition to be, and those
/// joined by `OR` of which one has to be.
fn collect_terms<'e>(
    table: &Table,
    condition: &'e Expr<usize>,
    terms: &mut Vec<Term>,
    choices: &mut Vec<&'e [Expr<usize>]>,
) {
    let mut add = |column: usize, op, value| {
        if let Some(test) = test(op, value, table.columns[column].data_type) {
            terms.push((column, test));
        }
    };
    match condition {
        Expr::And(parts) => {
            for part in parts {
                collect_terms(table, part, terms, choices);
            }
        }
        Expr::Or(parts) => choices.push(parts),
        Expr::Compare(op, left, right) => {
            let (column, op, value) = match (&**left, &**right) {
                (Expr::Column(column), value) => (*column, *op, value),
                (value, Expr::Column(column)) => (*column, turned_around(*op), value),
                _ => return,
            };
            if let Some(value) = constant(value) {
                add(column, op, value);
            }
        }
        Expr::Between {
            operand,
            low,
            high,
            negated: false,
        } => {
            if let Expr::Column(column) = **operand {
                for (op, value) in [(CompareOp::GreaterEq, low), (CompareOp::LessEq, high)] {
                    if let Some(value) = constant(value) {
                        add(column, op, value);
                    }
                }
            }
        }
        Expr::In {
            operand,
            list,
            negated: false,
        } => {
            if let Expr::Column(column) = **operand
                && let Some(values) = list.iter().map(constant).collect::<Option<Vec<_>>>()
                && let data_type = table.columns[column].data_type
                && !values.iter().any(|value| is_rounded(data_type, value))
            {
                let values = values.into_iter().filter(|value| *value != Value::Null);
                let values = values.filter_map(|value| same(value, data_type));
                terms.push((column, Test::OneOf(values.collect())));
            }
        }
        Expr::IsNull {
            operand,
            negated: false,
        } => {
            if let Expr::Column(column) = **operand {
                terms.push((column, Test::OneOf(vec![Value::Null])));
            }
        }
        _ => {}
    }
}

/// The value of this type that is the same, if there is one.
fn same(value: Value, data_type: DataType) -> Option<Value> {
    let (value, is_same) = number::floor(value, data_type)?;
    is_same.then_some(value)
}

/// Whether values of this type are rounded to be compared with another. An index
/// has them as they are.
fn is_rounded(data_type: DataType, other: &Value) -> bool {
    number::is_decimal(data_type) && matches!(other, Value::Real(_))
}

/// What a comparison with a value demands of a column of this type, unless it
/// doesn't help.
fn test(op: CompareOp, value: Value, data_type: DataType) -> Option<Test> {
    let never = Some(Test::OneOf(Vec::new()));
    // No comparison with NULL is true.
    if value == Value::Null {
        return never;
    }
    if is_rounded(data_type, &value) {
        return None;
    }
    match op {
        CompareOp::NotEq => None,
        CompareOp::Eq => Some(Test::OneOf(same(value, data_type).into_iter().collect())),
        // Another number can be between two values of the type, or outside of all.
        _ => match (number::floor(value, data_type), op) {
            (Some((value, true)), op) => Some(Test::Compare(op, value)),
            (Some((value, false)), CompareOp::Less | CompareOp::LessEq) => {
                Some(Test::Compare(CompareOp::LessEq, value))
            }
            (Some((value, false)), _) => Some(Test::Compare(CompareOp::Greater, value)),
            (None, CompareOp::Less | CompareOp::LessEq) => never,
            (None, _) => None,
        },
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

/// The value of an expression without columns, if it has one.
fn constant(expr: &Expr<usize>) -> Option<Value> {
    if !expr::is_constant(expr) {
        return None;
    }
    // If it has none, that is an error when it is evaluated for a row.
    expr::evaluate(expr, &[], &mut ()).ok()
}

/// The entries that start with `prefix`, and whose next column meets all of these
/// comparisons, and isn't `NULL` if that is demanded.
fn range(prefix: &[u8], comparisons: &[(CompareOp, &Value)], not_null: bool) -> Range {
    let mut start = prefix.to_vec();
    let mut end = entry::after(prefix);
    if not_null || !comparisons.is_empty() {
        // No comparison with NULL is true.
        let null = [prefix, &entry::encode(&[Value::Null])].concat();
        start = entry::after(&null).unwrap_or(null);
    }
    for (op, value) in comparisons {
        let key = [prefix, &entry::encode(std::slice::from_ref(value))].concat();
        // Keys go on after the value, so those with it are between these two.
        let after = entry::after(&key);
        match op {
            CompareOp::Less => end = least(end, Some(key)),
            CompareOp::LessEq => end = least(end, after),
            CompareOp::Greater => start = start.max(after.unwrap_or(key)),
            CompareOp::GreaterEq => start = start.max(key),
            CompareOp::Eq | CompareOp::NotEq => unreachable!("these aren't ranges"),
        }
    }
    Range {
        start,
        end,
        single: false,
    }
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
    use crate::sql::ast::{Column, Command, Statement};
    use crate::sql::parse_command;

    /// A table with the integers `a` to `d`, and an index for each list of
    /// columns, whose root page is its place in the list.
    fn table(indexes: &[(bool, &[usize])]) -> Table {
        let columns = ["a", "b", "c", "d"].map(|name| Column {
            default: None,
            identity: None,
            added: None,
            name: name.into(),
            data_type: DataType::Integer,
            not_null: false,
        });
        let indexes = indexes.iter().enumerate();
        let indexes =
            indexes.map(|(i, (unique, columns))| Index::sample(i as u32, columns, *unique));
        Table::sample(columns.to_vec(), indexes.collect())
    }

    fn condition(table: &Table, sql: &str) -> Expr<usize> {
        let sql = format!("SELECT * FROM t WHERE {sql}");
        let Ok(Command::Statement(Statement::Select(select))) = parse_command(&sql) else {
            unreachable!()
        };
        let scope = crate::scope::Scope::of_table(table);
        expr::bind(select.filter.unwrap(), &|name| scope.resolve(name))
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
            ("a = 1 OR c = 1", None),
            ("a = 1 OR b > 1", None),
            ("NOT a = 1", None),
            ("a <> 1", None),
            ("a IS NOT NULL", None),
            ("a NOT IN (1, 2)", None),
            ("a IN (1, b)", None),
            ("a IN (1, 1 / 0)", None),
            ("a = b", None),
            ("1 = 1", None),
            ("a = -(-9223372036854775808)", None),
            ("a + 0 = 1", None),
            ("a = 1 / 0", None),
            ("a NOT BETWEEN 1 AND 2", None),
            ("a = 2 * 3 - LENGTH('abc')", Some(0)),
            ("d BETWEEN 1 AND 2", Some(2)),
            ("d BETWEEN a AND 2", Some(2)),
            ("a IS NULL", Some(0)),
            ("d IS NULL AND a = 1", Some(0)),
            ("a IN (1, 2) AND d IN (1, 2)", Some(2)),
            ("a IN (1, 2, 3) AND b = 1", Some(1)),
            // Of two that are as good otherwise, the one with fewer ranges.
            ("a IN (1, 2) AND b = 1 AND c = 1", Some(3)),
            ("a IN (1, 2) AND b < 5", Some(0)),
            // Each side can use what is outside.
            ("b = 1 AND (c = 1 OR c = 2)", Some(3)),
            ("a = 1 AND (d > 1 OR c = 1)", Some(0)),
            ("d = 1 OR d IN (2, 3) OR (d = 4 AND a = 1)", Some(2)),
        ] {
            let found = find(&table, &condition(&table, sql));
            let found = found.map(|lookups| {
                assert_eq!(lookups.len(), 1, "{sql}");
                lookups[0].index.root
            });
            assert_eq!(found, expected, "{sql}");
        }
        for sql in [
            "a = NULL",
            "c > NULL AND a = 1",
            "b IN (NULL)",
            "c BETWEEN 1 AND NULL",
            "a = NULL OR (b = 1 AND c <> NULL)",
        ] {
            let found = find(&table, &condition(&table, sql));
            assert_eq!(found, Some(Vec::new()), "{sql}");
        }
        let many = (0..200)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let many = format!("a = 1 AND d IN ({many})");
        for (sql, expected) in [
            ("a = 1 OR b = 1", vec![(0, 1), (1, 1)]),
            ("a = 1 OR b = 1 OR (a = 2 AND c = 7)", vec![(0, 2), (1, 1)]),
            (
                "c > 5 AND (d = 1 OR (a = 1 OR a = 1 OR a IS NULL))",
                vec![(2, 1), (0, 2)],
            ),
            ("a IN (1, 2, 3, 2, NULL)", vec![(0, 3)]),
            ("a IN (NULL)", vec![]),
            ("b IN (1, 2) AND c IN (1, 2, 3)", vec![(3, 6)]),
            ("a < 5 OR a > 7 OR a BETWEEN 4 AND 6", vec![(0, 2)]),
            // The values of d lead to one row each, but they are many.
            ("a = 1 AND d IN (1, 2)", vec![(2, 2)]),
            (&many, vec![(0, 1)]),
        ] {
            let found = find(&table, &condition(&table, sql)).unwrap();
            let found = found
                .iter()
                .map(|lookup| (lookup.index.root, lookup.ranges.len()));
            assert_eq!(found.collect::<Vec<_>>(), expected, "{sql}");
        }
        // Long lists are only used as far as they help.
        let list = |count: i64| {
            (0..count)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let sides = |count: i64| {
            (0..count)
                .map(|i| format!("a = {i}"))
                .collect::<Vec<_>>()
                .join(" OR ")
        };
        for (sql, expected) in [
            (format!("b = 1 AND c IN ({})", list(1000)), Some(1000)),
            (format!("b = 1 AND a IN ({})", list(1001)), Some(1)),
            (format!("b IN ({0}) AND a IN ({0})", list(500)), Some(500)),
            (format!("b IN ({}) AND a = 1", list(5000)), Some(5000)),
            (format!("a IN ({})", list(100_001)), None),
            (sides(3000), Some(3000)),
            (
                format!("a IN ({}) AND (c = 1 OR c = 2)", list(60_000)),
                Some(60_000),
            ),
        ] {
            let found = find(&table, &condition(&table, &sql));
            let found = found.map(|lookups| lookups[0].ranges.len());
            assert_eq!(found, expected, "{}", &sql[..30]);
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
            "a IS NULL",
            "a IS NULL AND b IS NULL AND c IS NULL",
            "a IS NULL AND b > 0",
            "a IN (0, -1, 255, NULL)",
            "a IN (0, 1) AND b IN (1, -1) AND c >= 0",
            "a = 0 OR a = 1",
            "a < 0 OR a > 1",
            "a <= 1 OR a >= 1",
            "a > 0 OR a = 1 OR a BETWEEN -1 AND 0",
            "a = 1 AND (b = 1 OR b IS NULL OR (b = 255 AND c < 1))",
        ] {
            let condition = condition(&table, sql);
            let lookups = find(&table, &condition).unwrap();
            let [lookup] = &lookups[..] else {
                panic!("{sql}");
            };
            assert!(lookup.ranges.iter().all(|range| !range.single));
            for a in values {
                for b in values {
                    for c in values {
                        let row = [value(a), value(b), value(c), Value::Null];
                        let (key, _) = index.entry(&row, u64::MAX).unwrap();
                        let inside = lookup.contains(&key);
                        let meets = expr::truth(&condition, &row, &mut ()).unwrap() == Some(true);
                        assert_eq!(inside, meets, "{sql}: {row:?}");
                        count += u32::from(inside);
                    }
                }
            }
        }
        assert!(count > 500, "{count}");
    }

    #[test]
    fn an_index_can_have_the_order() {
        let mut table = table(&[
            (false, &[0, 1]),
            (false, &[2]),
            (true, &[3]),
            (false, &[2, 0]),
        ]);
        table.columns[3].not_null = true;
        for (sql, order, expected) in [
            ("TRUE", "0", Some((0, false))),
            ("TRUE", "0 1", Some((0, false))),
            ("TRUE", "-0 -1", Some((0, true))),
            ("TRUE", "0 -1", None),
            ("TRUE", "1", None),
            ("TRUE", "0 1 2", None),
            // Nothing after a unique column makes a difference.
            ("TRUE", "-3 0", Some((2, true))),
            // Columns with a certain value don't count.
            ("a = 1", "1", Some((0, false))),
            ("a = 1", "0 -1", Some((0, true))),
            ("b = 1", "0", Some((0, false))),
            ("b = 1", "1 0", Some((0, false))),
            ("a = 1", "0", Some((0, false))),
            ("c = 1", "0", Some((3, false))),
            ("c = 1 AND a > 5", "0", Some((3, false))),
            // Another index leads to fewer rows.
            ("a = 1", "2", None),
            ("a > 1", "2", None),
            ("c = 1", "3", None),
            ("d = 1", "0", None),
            ("a IN (1, 2)", "1", None),
            ("c IN (1, 2)", "2", None),
            ("a = 1 OR c = 2", "3", None),
            // It is as good as the other one, but may lead to other rows.
            ("a = 1 AND c = 1 AND b = 1", "3", None),
            ("c > 1 AND a > 1", "0", Some((0, false))),
            ("c > 1 AND a > 1", "2", None),
            // This one leads nowhere else.
            ("b > 1", "0", Some((0, false))),
            ("a > 1", "0", Some((0, false))),
        ] {
            let condition = condition(&table, sql);
            let order: Vec<SortKey> = order
                .split(' ')
                .map(|key| {
                    (
                        key.trim_start_matches('-').parse().unwrap(),
                        key.starts_with('-'),
                    )
                })
                .collect();
            let found = in_order(&table, Some(&condition), &order, false);
            let found = found.map(|ordered| (ordered.index.root, ordered.descending));
            assert_eq!(found, expected, "{sql}: {order:?}");
        }
        // Without NULL, for the smallest value of a column.
        let condition = condition(&table, "a = 1");
        let found = in_order(&table, Some(&condition), &[(1, false)], true).unwrap();
        let key = |b| found.index.entry(&[Value::Integer(1), b], 0).unwrap().0;
        assert!(!found.range.contains(&key(Value::Null)));
        assert!(found.range.contains(&key(Value::Integer(i64::MIN))));
    }
}
