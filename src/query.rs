//! Runs queries.
//!
//! A query is a chain of steps. Each asks the one before it for a row whenever
//! it needs one, so no more rows are read than necessary, and only those steps
//! that need many rows at once keep them in memory.

use crate::catalog::{Catalog, Table};
use crate::changes::{Changes, RowId, Scan};
use crate::error::{Error, Result};
use crate::expr;
use crate::lookup;
use crate::sql::ast::{Column, Expr, Item, Select};
use crate::storage::pager::Pager;
use crate::value::{DataType, Value};

/// What a query reads from.
pub struct Source<'a> {
    pub pager: &'a mut Pager,
    pub changes: &'a Changes,
}

pub type Row = Vec<Value>;

pub trait Step {
    /// The next row, or `None` if there are no more.
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>>;
}

pub struct Query {
    /// The names of the result's columns.
    pub columns: Vec<String>,
    pub step: Box<dyn Step>,
}

/// Checks a query against the catalog, and decides how to run it.
pub fn plan(catalog: &Catalog, select: Select) -> Result<Query> {
    let table = select.table.map(|name| catalog.table(&name)).transpose()?;
    let resolve = |name: &str| match table {
        Some(table) => table.resolve(name),
        None => Err(Error::Semantic(format!(
            "there is no column '{name}' without a table"
        ))),
    };

    let (mut columns, mut exprs) = (Vec::new(), Vec::new());
    for item in select.items {
        match (item, table) {
            (Item::All, None) => {
                return Err(Error::Semantic("'*' needs a table to read from".into()));
            }
            (Item::All, Some(table)) => {
                columns.extend(table.columns.iter().map(|column| column.name.clone()));
                exprs.extend((0..table.columns.len()).map(Expr::Column));
            }
            (Item::Expr(expr, name), _) => {
                exprs.push(expr::bind(expr, &resolve)?.0);
                columns.push(name);
            }
        }
    }

    let step: Box<dyn Step> = match table {
        Some(table) => Box::new(Read::new(table, select.filter)?),
        None => {
            let filter = select.filter;
            let filter = filter.map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &resolve));
            Box::new(Once {
                filter: filter.transpose()?,
                done: false,
            })
        }
    };
    // Often the result is just the rows of the table.
    let width = table.map_or(0, |table| table.columns.len());
    let mut places = exprs.iter().enumerate();
    let is_same = exprs.len() == width
        && places.all(|(place, expr)| matches!(expr, Expr::Column(index) if *index == place));
    let step = match is_same {
        true => step,
        false => Box::new(Calculate { input: step, exprs }),
    };
    Ok(Query { columns, step })
}

/// A single row without columns, if the condition is true.
struct Once {
    filter: Option<Expr<usize>>,
    done: bool,
}

impl Step for Once {
    fn next(&mut self, _: &mut Source) -> Result<Option<Row>> {
        let first = !std::mem::replace(&mut self.done, true);
        Ok((first && meets(&self.filter, &[])?).then(Row::new))
    }
}

/// Reads the rows of a table that meet a condition. Reads only some of the
/// others if an index helps.
pub struct Read {
    scan: Scan,
    table: String,
    columns: Vec<Column>,
    filter: Option<Expr<usize>>,
}

impl Read {
    pub fn new(table: &Table, filter: Option<Expr>) -> Result<Read> {
        let resolve = |name: &str| table.resolve(name);
        let filter = filter.map(|f| expr::bind_as(f, DataType::Boolean, "WHERE", &resolve));
        let filter = filter.transpose()?;
        let lookup = filter
            .as_ref()
            .and_then(|filter| lookup::find(table, filter));
        Ok(Read {
            scan: Scan::new(table.id, lookup),
            table: table.name.clone(),
            columns: table.columns.clone(),
            filter,
        })
    }

    pub fn next_with_id(&mut self, source: &mut Source) -> Result<Option<(RowId, Row)>> {
        while let Some((id, row)) = self.scan.next(source.pager, source.changes)? {
            self.check(&row)?;
            if meets(&self.filter, &row)? {
                return Ok(Some((id, row)));
            }
        }
        Ok(None)
    }

    /// Makes sure that a row from the file fits its table.
    fn check(&self, row: &[Value]) -> Result<()> {
        let mut columns = self.columns.iter().zip(row);
        let fits = row.len() == self.columns.len()
            && columns.all(|(column, value)| match value.data_type() {
                Some(data_type) => data_type == column.data_type,
                None => !column.not_null,
            });
        if fits {
            Ok(())
        } else {
            let message = format!("a row doesn't fit table '{}'", self.table);
            Err(Error::corrupt(message))
        }
    }
}

impl Step for Read {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        Ok(self.next_with_id(source)?.map(|(_, row)| row))
    }
}

fn meets(filter: &Option<Expr<usize>>, row: &[Value]) -> Result<bool> {
    Ok(match filter {
        Some(filter) => expr::truth(filter, row)? == Some(true),
        None => true,
    })
}

/// Makes a row out of expressions.
struct Calculate {
    input: Box<dyn Step>,
    exprs: Vec<Expr<usize>>,
}

impl Step for Calculate {
    fn next(&mut self, source: &mut Source) -> Result<Option<Row>> {
        let Some(row) = self.input.next(source)? else {
            return Ok(None);
        };
        let mut values = Vec::with_capacity(self.exprs.len());
        for expr in &self.exprs {
            values.push(expr::evaluate(expr, &row)?);
        }
        Ok(Some(values))
    }
}
