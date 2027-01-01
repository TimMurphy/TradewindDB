//! Combines the rows of several queries: `UNION`, `INTERSECT` and `EXCEPT`.

use std::collections::HashMap;

use crate::error::{Error, Result};
use crate::expr::ExprType;
use crate::group::{Distinct, ENTRY};
use crate::join::Input;
use crate::nested;
use crate::number;
use crate::query::{self, Plan, Row, Source, Step, Unique};
use crate::runs::{Parts, size};
use crate::sql::ast::{Select, SetOperator};
use crate::storage::pager::Pager;
use crate::value::Value;

/// Checks and plans queries that are combined. Also returns the names and types
/// of their columns.
pub fn bind(
    source: &mut Source,
    operator: SetOperator,
    queries: Vec<Select>,
) -> Result<(Input, Vec<(String, ExprType)>)> {
    let (mut columns, mut steps, mut rows): (Vec<(String, ExprType)>, _, _) =
        (Vec::new(), Vec::new(), 0.0);
    let mut all_types = Vec::new();
    for (number, query) in queries.into_iter().enumerate() {
        rows += nested::estimate_rows(source, &query)?;
        let query = query::plan(source, query)?;
        steps.push(query.step);
        all_types.push(query.types.clone());
        if number == 0 {
            columns = query.columns.into_iter().zip(query.types).collect();
            continue;
        }
        if query.types.len() != columns.len() {
            return Err(Error::Semantic(format!(
                "queries can only be combined if they have the same number of columns, but the \
                 first has {}, and another one {}",
                columns.len(),
                query.types.len()
            )));
        }
        for ((name, first), other) in columns.iter_mut().zip(query.types) {
            *first = match (*first, other) {
                (Some(first), Some(other)) => Some(number::common(first, other).ok_or_else(|| {
                    Error::Type(format!(
                        "column '{name}' is {first} in one of the combined queries, and {other} \
                         in another"
                    ))
                })?),
                (first, other) => first.or(other),
            };
        }
    }
    let common: Vec<_> = columns.iter().map(|(_, data_type)| *data_type).collect();
    let steps = steps.into_iter().zip(all_types);
    let steps: Vec<_> = steps
        .map(|(step, types)| query::widen(step, &types, &common))
        .collect();
    let step: Box<dyn Step> = match operator {
        SetOperator::UnionAll => Box::new(Append::new(steps)),
        SetOperator::Union => Box::new(Unique {
            input: Some(Box::new(Append::new(steps))),
            rows: Distinct::default(),
        }),
        SetOperator::Intersect | SetOperator::Except => Box::new(Compare {
            rows: Compared::new(operator, steps.len()),
            queries: steps,
            is_read: false,
        }),
    };
    let step = Some(step);
    Ok((Input::Query { step, rows }, columns))
}

/// Takes the rows of queries one after the other.
struct Append {
    queries: std::vec::IntoIter<Box<dyn Step>>,
    current: Option<Box<dyn Step>>,
}

impl Append {
    fn new(queries: Vec<Box<dyn Step>>) -> Append {
        Append {
            queries: queries.into_iter(),
            current: None,
        }
    }
}

impl Step for Append {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        loop {
            if let Some(query) = &mut self.current
                && let Some(row) = query.next(source)?
            {
                return Ok(Some(row));
            }
            self.current = self.queries.next();
            if self.current.is_none() {
                return Ok(None);
            }
        }
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        plan.add("take the rows of each query, one after the other");
        explain_all(self.queries.as_slice(), source, plan)
    }
}

fn explain_all(queries: &[Box<dyn Step>], source: &mut Source, plan: &mut Plan) -> Result<()> {
    for query in queries {
        plan.branch(|plan| query.explain(source, plan))?;
    }
    Ok(())
}

/// Keeps rows of the first query, depending on whether the others have them.
struct Compare {
    queries: Vec<Box<dyn Step>>,
    rows: Compared,
    is_read: bool,
}

impl Step for Compare {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        if !self.is_read {
            for (number, mut query) in std::mem::take(&mut self.queries).into_iter().enumerate() {
                while let Some(row) = query.next(source)? {
                    self.rows.push(source.pager, row, number)?;
                }
            }
            self.rows.finish_part();
            self.is_read = true;
        }
        self.rows.next(source.pager)
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        plan.add(match self.rows.operator {
            SetOperator::Intersect => "keep the rows that all queries have, with a hash table",
            _ => "keep the rows that only the first query has, with a hash table",
        });
        explain_all(&self.queries, source, plan)
    }
}

/// The different rows of the first query, and which others have them too.
struct Compared {
    operator: SetOperator,
    /// How many queries there are.
    count: usize,
    /// The place of each row in `last`.
    places: HashMap<Row, usize>,
    /// The number of the last query that had the row. For `INTERSECT`, only counts
    /// as long as all queries so far had it.
    last: Vec<usize>,
    used: usize,
    /// Rows that weren't there when there was no more space, and in each the number
    /// of its query after the last column.
    parts: Parts,
    done: std::vec::IntoIter<Row>,
}

impl Compared {
    fn new(operator: SetOperator, count: usize) -> Compared {
        Compared {
            operator,
            count,
            places: HashMap::new(),
            last: Vec::new(),
            used: 0,
            parts: Parts::default(),
            done: Vec::new().into_iter(),
        }
    }

    /// Adds a row of the query with this number. Those of the first one come first.
    fn push(&mut self, pager: &mut Pager, mut row: Row, number: usize) -> Result<()> {
        if let Some(&place) = self.places.get(&row) {
            if self.operator == SetOperator::Except || self.last[place] + 1 == number {
                self.last[place] = self.last[place].max(number);
            }
            return Ok(());
        }
        // There is space for at least one, so this always gets anywhere.
        let is_full = self.used > pager.memory();
        if number == 0 && !is_full {
            self.used += size(&row) + ENTRY + size_of::<usize>();
            self.places.insert(row, self.last.len());
            self.last.push(0);
        } else if number == 0 || self.parts.has_new() {
            // It may be among those that there was no space for.
            row.push(Value::Integer(number as i64));
            self.parts.push(pager, &row[..row.len() - 1], &row)?;
        }
        Ok(())
    }

    /// Finds out which rows stay, in the order in which they came.
    fn finish_part(&mut self) {
        let mut rows = vec![None; self.last.len()];
        let wanted = match self.operator {
            SetOperator::Intersect => self.count - 1,
            _ => 0,
        };
        for (row, place) in std::mem::take(&mut self.places) {
            if self.last[place] == wanted {
                rows[place] = Some(row);
            }
        }
        self.last.clear();
        self.used = 0;
        let rows: Vec<Row> = rows.into_iter().flatten().collect();
        self.done = rows.into_iter();
    }

    fn next(&mut self, pager: &mut Pager) -> Result<Option<Row>> {
        loop {
            if let Some(row) = self.done.next() {
                return Ok(Some(row));
            }
            let Some(mut part) = self.parts.next(pager)? else {
                return Ok(None);
            };
            while let Some(mut row) = part.next(pager)? {
                let Some(Value::Integer(number)) = row.pop() else {
                    return Err(Error::corrupt("a temporary file has a wrong row"));
                };
                self.push(pager, row, number as usize)?;
            }
            self.finish_part();
        }
    }
}
