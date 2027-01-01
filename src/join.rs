//! Joins tables.

use std::sync::Arc;

use crate::catalog::{Catalog, Table};
use crate::error::Result;
use crate::expr;
use crate::query::{Plan, Read, Row, Source, Step};
use crate::runs;
use crate::scope::Scope;
use crate::sql::ast::{CompareOp, Expr, JoinCondition, Joined};
use crate::value::{DataType, Value};

/// A table of a query, and how it is joined with the ones before it.
pub struct Part {
    pub table: Arc<Table>,
    /// Is about the columns of all tables up to this one.
    condition: Option<Expr<usize>>,
    /// Whether rows stay that have no partner in this table.
    keep: bool,
}

/// Finds the tables in `FROM`, and the columns that their conditions are about.
pub fn bind(catalog: &Catalog, tables: Vec<Joined>) -> Result<(Scope, Vec<Part>)> {
    let mut scope = Scope::default();
    let mut parts = Vec::with_capacity(tables.len());
    for joined in tables {
        let table = catalog.table(&joined.table)?.clone();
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
        });
    }
    Ok((scope, parts))
}

/// Joins tables in the order in which they are given. The rows have the columns
/// of all of them.
pub fn join(parts: Vec<Part>) -> Option<Box<dyn Step>> {
    let mut parts = parts.into_iter();
    let mut step: Box<dyn Step> = Box::new(Read::new(&parts.next()?.table, None));
    for part in parts {
        step = Box::new(Pairs::new(step, part));
    }
    Some(step)
}

/// Compares each row so far with each row of another table.
///
/// It takes as many of the rows so far as fit in memory, and then goes through
/// the other table once for all of them.
struct Pairs {
    /// The rows so far. `None` once all have been read.
    left: Option<Box<dyn Step>>,
    right: Part,
    /// Rows so far, and whether they have had a partner. They have space for the
    /// columns of the other table, which is filled with `NULL`.
    block: Vec<(Row, bool)>,
    /// Goes through the other table. `None` once that is done for this block.
    scan: Option<Read>,
    /// The row of the other table that is being compared.
    current: Row,
    /// Which row of the block comes next.
    next: usize,
}

impl Pairs {
    fn new(left: Box<dyn Step>, right: Part) -> Pairs {
        Pairs {
            left: Some(left),
            right,
            block: Vec::new(),
            scan: None,
            current: Row::new(),
            next: 0,
        }
    }

    /// Takes the next rows. Returns whether there were any.
    fn fill(&mut self, source: &mut Source) -> Result<bool> {
        self.block.clear();
        let mut used = 0;
        while let Some(left) = &mut self.left
            && used <= source.pager.memory()
        {
            match left.next(source)? {
                Some(mut row) => {
                    row.resize(row.len() + self.right.table.columns.len(), Value::Null);
                    used += runs::size(&row);
                    self.block.push((row, false));
                }
                None => self.left = None,
            }
        }
        self.next = self.block.len();
        self.scan = Some(Read::new(&self.right.table, None));
        Ok(!self.block.is_empty())
    }
}

impl Step for Pairs {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        let width = self.right.table.columns.len();
        loop {
            // Each row of the block with the current one of the other table.
            if self.scan.is_some() {
                while let Some((row, has_partner)) = self.block.get_mut(self.next) {
                    self.next += 1;
                    let Some(condition) = &self.right.condition else {
                        let mut row = row.clone();
                        let start = row.len() - width;
                        row[start..].clone_from_slice(&self.current);
                        return Ok(Some(row));
                    };
                    // The values are only lent to the row, because most don't
                    // fit, and copying them takes time.
                    let start = row.len() - width;
                    row[start..].swap_with_slice(&mut self.current);
                    let fits = expr::truth(condition, row);
                    let found = matches!(fits, Ok(Some(true))).then(|| row.clone());
                    row[start..].swap_with_slice(&mut self.current);
                    fits?;
                    if let Some(row) = found {
                        *has_partner = true;
                        return Ok(Some(row));
                    }
                }
            }
            if let Some(scan) = &mut self.scan {
                source.pager.interrupter().check()?;
                self.next = 0;
                match scan.next(source)? {
                    Some(row) => self.current = row,
                    None => self.scan = None,
                }
                continue;
            }
            // At the end of a block, the rows without a partner.
            if self.right.keep {
                while let Some((row, has_partner)) = self.block.get_mut(self.next) {
                    self.next += 1;
                    if !*has_partner {
                        return Ok(Some(std::mem::take(row)));
                    }
                }
            }
            if self.left.is_none() || !self.fill(source)? {
                self.block.clear();
                return Ok(None);
            }
        }
    }

    fn explain(&self, source: &mut Source, plan: &mut Plan) -> Result<()> {
        plan.add(match (self.right.keep, &self.right.condition) {
            (false, None) => "join each row with each row",
            (false, Some(_)) => "compare each row with each row, and join those that fit",
            (true, _) => {
                "compare each row with each row, join those that fit, and keep the rest of the first"
            }
        });
        if let Some(left) = &self.left {
            plan.branch(|plan| left.explain(source, plan))?;
        }
        Read::new(&self.right.table, None).explain(source, plan)
    }
}
