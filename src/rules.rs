//! The rules that the rows of a table have to follow.

use crate::catalog::{Check, Table};
use crate::error::{Error, Result};
use crate::expr;
use crate::nested;
use crate::prepared;
use crate::scope::Scope;
use crate::sql::ast::Expr;
use crate::time::Timestamp;
use crate::value::{DataType, Value};

/// The `CHECK`s of a table that a statement can break.
pub struct Checks<'t> {
    table: &'t Table,
    checks: Vec<(&'t Check, Expr<usize>)>,
}

impl Checks<'_> {
    /// Those that use one of the columns for which `is_set` says so, or none at
    /// all. Fails if one of them makes no sense. `now` is the time of the statement.
    pub fn new(
        table: &Table,
        now: Timestamp,
        is_set: impl Fn(usize) -> bool,
    ) -> Result<Checks<'_>> {
        let scope = Scope::of_table(table);
        let mut checks = Vec::new();
        for check in &table.checks {
            let expr = check.condition.expr.clone();
            if nested::has_subquery(&expr) {
                return Err(Error::Semantic("CHECK can't have a query".into()));
            }
            let expr = prepared::insert_now(expr, now)?;
            let resolve = |name: &_| scope.resolve(name);
            let expr = expr::bind_as(expr, DataType::Boolean, "CHECK", &resolve)?;
            let mut used = vec![false; table.columns.len()];
            expr::add_columns(&expr, &mut used);
            let mut places = used.iter().enumerate().filter(|(_, used)| **used);
            if places.clone().next().is_none() || places.any(|(place, _)| is_set(place)) {
                checks.push((check, expr));
            }
        }
        Ok(Checks { table, checks })
    }

    /// Marks the columns that they use.
    pub fn add_columns(&self, columns: &mut [bool]) {
        for (_, expr) in &self.checks {
            expr::add_columns(expr, columns);
        }
    }

    /// Fails if one of them isn't true for a new or changed row. It doesn't count if
    /// it is unknown.
    pub fn test(&self, row: &[Value]) -> Result<()> {
        for (check, expr) in &self.checks {
            if expr::truth(expr, row, &mut ())? == Some(false) {
                return Err(Error::Constraint(format!(
                    "a row of table '{}' breaks the rule '{}': CHECK ({})",
                    self.table.name, check.name, check.condition.sql
                )));
            }
        }
        Ok(())
    }
}
